use anyhow::Context as _;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::sync::{Mutex, RwLock, mpsc};

use crate::AppState;
use crate::agent;
use crate::auth::decode_jwt;
use crate::crdt::WireOperation;
use crate::errors::AppError;
use crate::models::{ChatMessage, Contract, Intent};
use crate::symbols::{self, Symbol};
use crate::team::{self, AgentActivity, TaskBoard};

/// The most one session's shared copy holds: files and bytes, per lane.
/// `MAX_SESSION_FILES` and `MAX_SESSION_MB` change them. Sharing this much
/// was tried (10,000 files, 230 MB of a real repository): it works, and
/// costs the server about half a gigabyte of memory while the session is live.
fn session_ceiling() -> (usize, usize) {
    static CEILING: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
    *CEILING.get_or_init(|| {
        let set = |name: &str, otherwise: usize| std::env::var(name).ok().and_then(|value| value.trim().parse().ok()).filter(|value| *value > 0).unwrap_or(otherwise);
        (set("MAX_SESSION_FILES", 15_000), set("MAX_SESSION_MB", 300) * 1024 * 1024)
    })
}

/// What the person sharing hears when the session can take no more.
const SESSION_FULL: &str = "This session's shared copy is full, so the rest wasn't sent. For a repository this large, each teammate clones it and joins from their own copy: I then sends only what changes.";

// A connection this far behind isn't slow, it's stalled: it gets dropped
// (and resyncs from a fresh snapshot when it reconnects) rather than holding
// an ever-growing queue in memory. Short of that, nothing is ever skipped.
const MAX_PENDING_PER_CONNECTION: usize = 20_000;

// Chat history is kept per-session, capped to the most recent N messages, so
// it can be used as context for the AI agent without growing unbounded. The
// full history lives in the `chat_messages` table.
const CHAT_HISTORY_CAP: usize = 50;

// How much history a (re)joining client gets up front; older pages are
// fetched on demand with `chat_history`.
const SNAPSHOT_CHAT_LIMIT: i64 = 100;
const MAX_CHAT_PAGE: i64 = 200;

// Trailing-edge debounce window for the save-watcher: a burst of saves to the
// same path within this window collapses into a single check after the burst
// goes quiet, instead of one LLM call per save.
const WATCHER_DEBOUNCE: Duration = Duration::from_secs(3);

/// The sender id used for messages the AI agent posts, and reserved so a
/// human can never trigger the agent by impersonating it.
pub const AGENT_USER_ID: &str = "agent";

/// One open websocket's outgoing queue.
struct Subscriber {
    id: u64,
    user_id: String,
    tx: mpsc::UnboundedSender<Message>,
    pending: Arc<AtomicUsize>,
    // The client applies file patches, so it gets a teammate's change as
    // the lines that changed rather than the whole file.
    patches: bool,
    // The git branch this connection's project is on ("" for none).
    branch: String,
    // Whether this person shares changes with teammates on other branches
    // (as context, never as files). Their choice; on unless they turn it off.
    share_across: bool,
    // Someone's phone (or another page) looking in: it isn't a place the
    // person works from, so it never moves their session away from their
    // computer, and it may only talk and hand a task to that computer.
    watcher: bool,
}

/// Which copy of the project's files a connection syncs with. Everyone on
/// the session's main branch (and anyone without git) shares the main lane,
/// which every existing feature works on. A teammate on another branch has
/// a lane of their own: their files sync only with others on that branch,
/// and everyone else gets their changes as context, never into their files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lane {
    Main,
    Branch(String),
}

impl Lane {
    /// The branch name history is kept under: "" for the main lane.
    pub fn history_key(&self) -> &str {
        match self {
            Lane::Main => "",
            Lane::Branch(branch) => branch,
        }
    }
}

/// A branch name as a client reports it, made safe to store and show: at
/// most 200 characters, no control characters. "" means no branch.
pub fn clean_branch(branch: &str) -> String {
    branch.trim().chars().filter(|c| !c.is_control()).take(200).collect()
}

/// What a newly connected socket reads its outgoing messages from.
pub struct PeerConnection {
    pub id: u64,
    pub rx: mpsc::UnboundedReceiver<Message>,
    pub pending: Arc<AtomicUsize>,
}

struct SessionChannel {
    // Each connection gets every message, in the same order as everyone
    // else: `broadcast` hands a message to all queues while holding this.
    subscribers: std::sync::Mutex<Vec<Subscriber>>,
    peers: HashSet<String>,
    // Open connections per person: someone with two windows (or a phone and
    // a laptop) is only gone when the last one closes.
    connections: HashMap<String, usize>,
    history: Vec<ChatMessage>,
    blueprint: String,
    // Keyed by path, not a single slot, so a session can later carry
    // multi-file context without a storage shape change.
    files: HashMap<String, String>,
    // Most-recently-saved path first. Used as the relevance tiebreaker in
    // `relevant_files` — the primary ranking is symbol/term overlap, not
    // recency, but recency still matters when nothing else distinguishes
    // two candidates.
    file_order: Vec<String>,
    // Structural index: top-level definition names per path, extracted via
    // tree-sitter (see `symbols.rs`). Recomputed whenever a path's content
    // changes. Empty for a path whose language isn't supported or that
    // hasn't been synced yet — `relevant_files` falls back to a raw
    // substring scan over `files` in that case.
    symbols: HashMap<String, Vec<Symbol>>,
    // The server's own mirror of each collaboratively-edited file's CRDT
    // buffer, keyed by path. Running with replica id `REMOTE_SERVER` so its
    // merges are attributable like any other peer's. `files`/`file_order`
    // stay the plain-text projection of this for everything that only needs
    // to read text (agent context, blueprint generation, the watcher).
    buffers: HashMap<String, text::Buffer>,
    // The branch the main lane is on: the first branch anyone in the
    // session reported. `None` until then.
    main_branch: Option<String>,
    // Other branches' files, by branch then path. Kept apart from `files`,
    // so nothing that reads the main lane ever sees another branch's code.
    branch_files: HashMap<String, HashMap<String, String>>,
    // The session has been told it holds as many files as it can: said
    // once, not for every file turned away after that.
    told_full: bool,
    // Stable per-session replica id per user, so a reconnecting client keeps
    // the same identity in the CRDT history instead of fragmenting across
    // multiple replica ids for the same person.
    next_replica_id: u16,
    // Phase 4 presence: the path each peer most recently opened, so a
    // (re)joining client can render "who's working on what" immediately
    // instead of waiting to observe every peer's next `file_open`.
    presence: HashMap<String, String>,
    // Monotonically increasing count of every chat message ever pushed to
    // this session, never decremented by `push_chat_message`'s cap-eviction
    // drain — unlike `history.len()` (capped, and reshuffled by `drain`),
    // this is a stable counter `last_seen_total_messages` can be compared
    // against regardless of how much drain has happened since.
    total_messages: u64,
    // `total_messages`'s value the last time each user disconnected — the
    // input to the Phase 7 async catch-up digest (`catch_up_digest`): on
    // rejoin, `total_messages - this` is how many messages they missed. A
    // user who's never left has no entry, which `catch_up_digest` treats as
    // "nothing to catch up on" rather than "catch up on the whole history."
    // Deliberately *not* a `history` vec index — `history` gets left-drained
    // once it exceeds `CHAT_HISTORY_CAP`, which would silently invalidate a
    // stored index into it (the index would land on the wrong message after
    // a drain shifted everything down), while this counter never does.
    last_seen_total_messages: HashMap<String, u64>,
    // Bumped on every meaningful activity (join, chat, save, merge) — the
    // input to `Hub::evict_idle_sessions`. Without this, `remove_peer` no
    // longer tearing down an empty channel (needed for Phase 7 resume)
    // would mean every session ever touched sits in memory forever; this
    // is what lets genuinely abandoned ones eventually be freed instead.
    last_activity: Instant,
    // Which user each CRDT replica id belongs to. Every buffer join mints a
    // fresh replica, so this is what lets a client attribute history it
    // replays to the person who wrote it.
    replica_authors: HashMap<u16, String>,
    // (replica id, lamport value) of every edit an AI agent made rather than
    // its human, so replayed history can say "bob's agent" instead of "bob".
    agent_edits: HashSet<(u16, u32)>,
    // What each file looked like when it entered the session, for files that
    // arrived by `file_save` rather than through a CRDT buffer (whose own
    // base text serves the same purpose).
    change_bases: HashMap<String, String>,
    // How many merges each CRDT-backed file has had, so only the newest one
    // stores its text (see `apply_buffer_op`).
    edit_sequence: HashMap<String, u64>,
    // Per-file summary of everything changed during the session — what the
    // Changes view lists, including files a viewer doesn't have open.
    changes: HashMap<String, FileChange>,
    // The observer's rolling summary of the discussion, and the last chat
    // message id it covers.
    digest: String,
    digest_through_id: i64,
    tasks: TaskBoard,
    // What each person's AI agent is doing right now, if anything.
    agent_activity: HashMap<String, AgentActivity>,
    // How each person's copy compares with main: files not in main yet,
    // and files in main they haven't taken yet. Counts only.
    track: HashMap<String, [u32; 2]>,
    // The same in git's terms, for someone on a branch of their own:
    // commits ahead of the session's main branch, and behind it.
    track_commits: HashMap<String, [u32; 2]>,
    // What each person says their branch holds that main doesn't: file
    // names by how far along they are, and the newest commits. Only what
    // they chose to show (see `BranchWork`).
    track_work: HashMap<String, BranchWork>,
    // The latest agent steps people shared, oldest first, for late joiners.
    agent_steps: std::collections::VecDeque<serde_json::Value>,
    // The latest agent runs, oldest first: each task an agent took on, how it
    // ended, and what teammates thought of the result.
    agent_runs: std::collections::VecDeque<AgentRun>,
    // Per person: when their current one-second window started, and how
    // many steps they've shared in it.
    step_rate: HashMap<String, (Instant, u32)>,
    // What each person's agents are editing right now: user id -> claims.
    // One agent per definition; the first claim on overlapping code wins.
    claims: HashMap<String, Vec<FileClaim>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct FileClaim {
    pub path: String,
    // Which of the user's agents, e.g. "agent panel" or "I-mode agent".
    pub holder: String,
    #[serde(default)]
    pub user_id: Option<String>,
    // The definitions being changed, e.g. "TaskStore.complete"; empty means
    // the whole file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<String>,
}

impl FileClaim {
    /// Whether two claims cover any of the same code: same file, and either
    /// one is whole-file or they share a definition.
    pub fn overlaps(&self, other: &FileClaim) -> bool {
        self.path == other.path
            && (self.symbols.is_empty()
                || other.symbols.is_empty()
                || self.symbols.iter().any(|symbol| other.symbols.contains(symbol)))
    }
}

/// Everything changed in one file during the session, relative to how the
/// file looked when it entered the session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    // Most recent first.
    pub authors: Vec<ChangeAuthor>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChangeAuthor {
    pub user_id: String,
    // "human" or "agent".
    pub origin: String,
    pub last_changed_at: i64,
}

pub const ORIGIN_AGENT: &str = "agent";
pub const ORIGIN_HUMAN: &str = "human";

fn normalized_origin(origin: Option<&str>) -> &'static str {
    match origin {
        Some(ORIGIN_AGENT) => ORIGIN_AGENT,
        _ => ORIGIN_HUMAN,
    }
}

/// Counts lines added and removed going from `base` to `current`.
pub fn line_change_counts(base: &str, current: &str) -> (usize, usize) {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_lines(base, current);
    let mut added = 0;
    let mut removed = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

impl FileChange {
    fn record(&mut self, user_id: &str, origin: &str, added: usize, removed: usize) {
        self.added = added;
        self.removed = removed;
        self.authors
            .retain(|author| !(author.user_id == user_id && author.origin == origin));
        self.authors.insert(
            0,
            ChangeAuthor {
                user_id: user_id.to_string(),
                origin: origin.to_string(),
                last_changed_at: chrono::Utc::now().timestamp(),
            },
        );
    }
}

// Tracks the latest file_save generation per (session_id, path) so the watcher
// can debounce: a save that arrives, then is immediately superseded by
// another save to the same path, never triggers its own LLM call.
type WatcherKey = (String, String);

pub struct BufferJoin {
    pub replica_id: clock::ReplicaId,
    pub text: String,
    pub base_text: String,
    pub operations: Vec<WireOperation>,
    pub replica_authors: Vec<(u16, String)>,
    pub agent_edits: Vec<(u16, u32)>,
}

/// One task an agent took on, from goal to review: the agent development
/// lifecycle as the team sees it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AgentRun {
    pub user_id: String,
    pub run_id: String,
    pub agent: String,
    pub goal: String,
    /// "running", then "done", "failed" or "stopped".
    pub status: String,
    pub files: Vec<String>,
    pub summary: Option<String>,
    pub reviews: Vec<RunReview>,
    pub started_at: String,
    pub updated_at: String,
    /// Tokens the run used, when its owner shares that.
    #[serde(default)]
    pub tokens: Option<u64>,
    /// Kept in team memory; not sent to clients.
    #[serde(skip)]
    pub remember: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RunReview {
    pub reviewer_id: String,
    /// "accepted" or "changes".
    pub verdict: String,
    pub note: Option<String>,
    pub at: String,
}

impl AgentRun {
    fn is_finished(&self) -> bool {
        self.status != "running"
    }
}

/// A document or picture part of the way in.
struct PendingBlob {
    path: String,
    hash: String,
    total: usize,
    next: usize,
    data: String,
}

/// What became of one part of a document or picture.
pub enum BlobPart {
    /// Taken; more to come.
    More,
    /// The last one: here is the whole file, as base64 text.
    Whole(String),
    /// Not taken, and why.
    Refused(String),
}

#[derive(Clone, Default)]
pub struct Hub {
    inner: Arc<RwLock<HashMap<String, SessionChannel>>>,
    // A document or picture arriving in parts, by the connection sending it:
    // one at a time each, so a connection can't pile them up.
    blob_parts: Arc<std::sync::Mutex<HashMap<u64, PendingBlob>>>,
    watcher_generations: Arc<RwLock<HashMap<WatcherKey, u64>>>,
    // Single-flight state for blueprint regeneration: a session_id in
    // `blueprint_inflight` has a job running; if another trigger arrives
    // while it's running, it's recorded in `blueprint_dirty` instead of
    // spawning a second concurrent job, and the running job re-runs exactly
    // once more after it finishes.
    blueprint_inflight: Arc<RwLock<HashSet<String>>>,
    blueprint_dirty: Arc<RwLock<HashSet<String>>>,
    // Same single-flight pattern as the blueprint pair above, for triage
    // runs — independent of it (a blueprint regen and a triage pass can
    // legitimately run concurrently; they write to different places).
    triage_inflight: Arc<RwLock<HashSet<String>>>,
    triage_dirty: Arc<RwLock<HashSet<String>>>,
    // Phase 6's "conflicts avoided" numbers, kept per session and pushed to
    // every peer on each change (see `broadcast_metrics`) so the overlay
    // ticks up live instead of needing a poll.
    metrics: Arc<RwLock<HashMap<String, SessionMetrics>>>,
    // Single-flight state for the team jobs (digest, assignment), keyed by
    // (session_id, job kind) — same pattern as the blueprint pair above.
    jobs_inflight: Arc<RwLock<HashSet<(String, &'static str)>>>,
    jobs_dirty: Arc<RwLock<HashSet<(String, &'static str)>>>,
    next_subscriber_id: Arc<AtomicU64>,
    // Serializes storing-and-broadcasting chat per session, so every client
    // receives messages in the order of their ids.
    chat_locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    // Where collision-prevention events go to be counted for the weekly
    // dashboard (see `stats.rs`). Unset in tests.
    event_sink: Arc<std::sync::OnceLock<crate::stats::EventSink>>,
    pub ai_budget: AiBudget,
}

/// Caps what one session, and the whole server, can spend of the shared AI
/// key per day. Estimated from token counts: a brake on runaway use, not
/// billing. Totals are also written to `ai_spend`, so a restart or redeploy
/// doesn't hand everyone a fresh allowance.
#[derive(Clone, Default)]
pub struct AiBudget {
    spent: Arc<std::sync::Mutex<HashMap<String, (String, f64)>>>,
    pool: Arc<std::sync::OnceLock<sqlx::SqlitePool>>,
}

/// The scope that totals every session.
const ALL_SESSIONS: &str = "*";

impl AiBudget {
    fn cap_usd() -> f64 {
        Self::env_cap("SESSION_DAILY_AI_CAP_USD", 2.0)
    }

    fn global_cap_usd() -> f64 {
        Self::env_cap("GLOBAL_DAILY_AI_CAP_USD", 25.0)
    }

    fn env_cap(name: &str, default: f64) -> f64 {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|cap: &f64| cap.is_finite() && *cap >= 0.0)
            .unwrap_or(default)
    }

    fn today() -> String {
        chrono::Utc::now().format("%Y-%m-%d").to_string()
    }

    /// Loads today's totals and keeps the pool for writing new ones.
    pub async fn restore(&self, pool: &sqlx::SqlitePool) {
        let today = Self::today();
        let rows: Vec<(String, f64)> = sqlx::query_as("SELECT scope, usd FROM ai_spend WHERE day = ?")
            .bind(&today)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
        if let Ok(mut spent) = self.spent.lock() {
            for (scope, usd) in rows {
                spent.insert(scope, (today.clone(), usd));
            }
        }
        let _ = self.pool.set(pool.clone());
        let _ = sqlx::query("DELETE FROM ai_spend WHERE day < ?")
            .bind(chrono::Utc::now().checked_sub_days(chrono::Days::new(60)).map(|day| day.format("%Y-%m-%d").to_string()))
            .execute(pool)
            .await;
    }

    pub fn record(&self, session_id: &str, cost_usd: f64) {
        let today = Self::today();
        self.record_on(session_id, cost_usd, &today);
        let Some(pool) = self.pool.get().cloned() else {
            return;
        };
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            for scope in [session_id.as_str(), ALL_SESSIONS] {
                let _ = sqlx::query(
                    "INSERT INTO ai_spend (scope, day, usd) VALUES (?, ?, ?) \
                     ON CONFLICT (scope, day) DO UPDATE SET usd = usd + excluded.usd",
                )
                .bind(scope)
                .bind(&today)
                .bind(cost_usd)
                .execute(&pool)
                .await;
            }
        });
    }

    fn record_on(&self, session_id: &str, cost_usd: f64, day: &str) {
        if !cost_usd.is_finite() || cost_usd <= 0.0 {
            return;
        }
        if let Ok(mut spent) = self.spent.lock() {
            for scope in [session_id, ALL_SESSIONS] {
                let entry = spent.entry(scope.to_string()).or_insert_with(|| (day.to_string(), 0.0));
                if entry.0 != day {
                    *entry = (day.to_string(), 0.0);
                }
                entry.1 += cost_usd;
            }
        }
    }

    /// Whether this session may make another call on the shared key today:
    /// both its own cap and the server-wide one have room.
    pub fn has_room(&self, session_id: &str) -> bool {
        let today = Self::today();
        self.has_room_on(session_id, &today, Self::cap_usd())
            && self.has_room_on(ALL_SESSIONS, &today, Self::global_cap_usd())
    }

    /// What this session has spent today and its cap, for showing people.
    pub fn status(&self, session_id: &str) -> (f64, f64) {
        let today = Self::today();
        let spent = self
            .spent
            .lock()
            .ok()
            .and_then(|spent| spent.get(session_id).filter(|(day, _)| *day == today).map(|(_, usd)| *usd))
            .unwrap_or(0.0);
        (spent, Self::cap_usd())
    }

    fn has_room_on(&self, scope: &str, day: &str, cap: f64) -> bool {
        let Ok(spent) = self.spent.lock() else {
            return false;
        };
        match spent.get(scope) {
            Some((spent_day, amount)) if spent_day == day => *amount < cap,
            _ => true,
        }
    }
}

async fn owner_id_for_requests(state: &AppState, session_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT owner_id FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None)
}

#[cfg(test)]
mod agent_step_tests {
    use super::*;

    #[test]
    fn shared_steps_are_checked_and_trimmed() {
        assert!(clean_agent_step("I-mode agent", "chatter", "hi", None).is_none());
        assert!(clean_agent_step("I-mode agent", "action", "   ", None).is_none());
        let long = "x".repeat(5_000);
        let (agent, kind, text, path) = clean_agent_step("", "reasoning", &long, Some("  ")).unwrap();
        assert_eq!((agent.as_str(), kind.as_str(), text.len(), path), ("agent", "reasoning", MAX_AGENT_STEP_CHARS, None));
    }

    #[tokio::test]
    async fn a_burst_of_steps_is_capped_and_history_stays_short() {
        let hub = Hub::new();
        let _peer = hub.add_peer("s", "u").await;
        let mut accepted = 0;
        for index in 0..25 {
            if hub.record_agent_step("s", "u", json!({"n": index})).await.is_some() {
                accepted += 1;
            }
        }
        assert_eq!(accepted, MAX_AGENT_STEPS_PER_SECOND);
        assert_eq!(hub.recent_agent_steps("s").await.len(), MAX_AGENT_STEPS_PER_SECOND as usize);
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    #[tokio::test]
    async fn a_person_is_gone_only_when_their_last_connection_closes() {
        let hub = Hub::new();
        let _laptop = hub.add_peer("s", "dave").await;
        // (Connections are counted here; `move_out_others` is what the
        // socket handler uses to keep one place per person.)
        let _phone = hub.add_peer("s", "dave").await;
        assert!(!hub.remove_peer("s", "dave").await, "one window closed, the other is still open");
        assert_eq!(hub.peer_ids("s").await, vec!["dave".to_string()]);
        assert!(hub.remove_peer("s", "dave").await);
        assert!(hub.peer_ids("s").await.is_empty());
    }

    #[tokio::test]
    async fn a_phone_looking_in_is_not_a_place_the_person_works_from() {
        let hub = Hub::new();
        let mut laptop = hub.add_peer("s", "dave").await;
        let mut phone = hub.add_watcher("s", "dave").await;
        assert!(hub.is_watcher("s", phone.id).await && !hub.is_watcher("s", laptop.id).await);
        // The phone doesn't count as dave being here twice, and closing it
        // isn't dave leaving.
        assert_eq!(hub.peer_ids("s").await, vec!["dave".to_string()]);
        // A task from the phone reaches the laptop only.
        assert!(hub.send_to_workplaces("s", "dave", &json!({"type": "remote_ask"})).await);
        assert!(matches!(laptop.rx.recv().await, Some(Message::Text(text)) if text.contains("remote_ask")));
        assert!(phone.rx.try_recv().is_err(), "the phone doesn't get its own task back");
        // Opening the session in a new window moves the laptop there, and
        // leaves the phone looking in.
        let new_window = hub.add_peer("s", "dave").await;
        assert_eq!(hub.move_out_others("s", "dave", new_window.id).await, 1);
        assert!(hub.is_watcher("s", phone.id).await, "the phone is still connected");
        // With no computer in the session there's nowhere to send a task.
        let alone = Hub::new();
        let _only_phone = alone.add_watcher("s", "erin").await;
        assert!(alone.peer_ids("s").await.is_empty());
        assert!(!alone.send_to_workplaces("s", "erin", &json!({"type": "remote_ask"})).await);
    }

    #[tokio::test]
    async fn opening_a_session_in_a_new_window_moves_it_there() {
        let hub = Hub::new();
        let mut old_window = hub.add_peer("s", "dave").await;
        let mut teammate = hub.add_peer("s", "erin").await;
        let new_window = hub.add_peer("s", "dave").await;
        assert_eq!(hub.move_out_others("s", "dave", new_window.id).await, 1);
        // The old window is told, then its connection ends.
        let told = old_window.rx.recv().await.expect("a message");
        assert!(matches!(&told, Message::Text(text) if text.contains("moved_elsewhere")));
        assert!(old_window.rx.recv().await.is_none());
        // Nobody else is moved, and dave is still here.
        assert!(teammate.rx.try_recv().is_err());
        assert_eq!(hub.move_out_others("s", "dave", new_window.id).await, 0);
        assert!(!hub.remove_peer("s", "dave").await, "the new window is still open");
    }
}

#[cfg(test)]
mod agent_run_tests {
    use super::*;

    fn run(user: &str, id: &str, status: &str) -> AgentRun {
        clean_agent_run(user, id, "I-mode agent", "Add a login page", status, &[], None, false).unwrap()
    }

    #[test]
    fn run_updates_are_checked_and_trimmed() {
        assert!(clean_agent_run("u", "bad id!", "a", "goal", "running", &[], None, false).is_none());
        assert!(clean_agent_run("u", "r1", "a", "goal", "sleeping", &[], None, false).is_none());
        assert!(clean_agent_run("u", "r1", "a", "   ", "running", &[], None, false).is_none());
        let files: Vec<String> = (0..80).map(|n| format!("src/{}.rs", n % 60)).collect();
        let run = clean_agent_run("u", "r1", "", &"g".repeat(900), "done", &files, Some("ok"), true).unwrap();
        assert_eq!((run.agent.as_str(), run.goal.len(), run.files.len()), ("agent", 500, MAX_RUN_FILES));
    }

    #[tokio::test]
    async fn a_run_goes_from_running_to_reviewed_and_never_back() {
        let hub = Hub::new();
        let _peer = hub.add_peer("s", "alice").await;
        hub.record_agent_run("s", run("alice", "r1", "running")).await.unwrap();

        // Nobody reviews a run that's still going, or their own.
        let verdict = |who: &str| RunReview { reviewer_id: who.into(), verdict: "accepted".into(), note: None, at: String::new() };
        assert_eq!(hub.review_agent_run("s", "alice", "r1", verdict("bob")).await.unwrap_err(), "the run hasn't finished");
        let mut done = run("alice", "r1", "done");
        done.files = vec!["src/login.rs".into()];
        let done = hub.record_agent_run("s", done).await.unwrap();
        assert_eq!(done.goal, "Add a login page");
        assert_eq!(hub.review_agent_run("s", "alice", "r1", verdict("alice")).await.unwrap_err(), "you can't review your own agent's run");

        // A second verdict from the same person replaces the first.
        hub.review_agent_run("s", "alice", "r1", verdict("bob")).await.unwrap();
        let mut changes = verdict("bob");
        changes.verdict = "changes".into();
        let reviewed = hub.review_agent_run("s", "alice", "r1", changes).await.unwrap();
        assert_eq!(reviewed.reviews.len(), 1);
        assert_eq!(reviewed.reviews[0].verdict, "changes");

        // A second click on the same thumb takes the review back.
        let mut withdrawn = verdict("bob");
        withdrawn.verdict = "withdrawn".into();
        let unreviewed = hub.review_agent_run("s", "alice", "r1", withdrawn).await.unwrap();
        assert!(unreviewed.reviews.is_empty());
        hub.review_agent_run("s", "alice", "r1", reviewed.reviews[0].clone()).await.unwrap();

        // A finished run doesn't start again, and keeps its reviews on update.
        assert!(hub.record_agent_run("s", run("alice", "r1", "running")).await.is_none());
        let runs = hub.recent_agent_runs("s").await;
        assert_eq!((runs.len(), runs[0].status.as_str(), runs[0].reviews.len()), (1, "done", 1));
    }
}

#[cfg(test)]
mod ai_budget_tests {
    use super::*;

    #[test]
    fn a_session_stops_at_its_cap_and_resets_the_next_day() {
        let budget = AiBudget::default();
        assert!(budget.has_room_on("s1", "d1", 1.0));
        budget.record_on("s1", 0.6, "d1");
        assert!(budget.has_room_on("s1", "d1", 1.0));
        budget.record_on("s1", 0.6, "d1");
        assert!(!budget.has_room_on("s1", "d1", 1.0));
        assert!(budget.has_room_on("s2", "d1", 1.0), "sessions are separate");
        assert!(budget.has_room_on("s1", "d2", 1.0), "a new day starts fresh");
        assert!(budget.has_room_on(ALL_SESSIONS, "d1", 2.0), "1.2 of 2.0 used across sessions");
        budget.record_on("s2", 0.9, "d1");
        assert!(!budget.has_room_on(ALL_SESSIONS, "d1", 2.0), "the server-wide total counts every session");
        budget.record_on("s3", f64::NAN, "d1");
        budget.record_on("s3", -5.0, "d1");
        assert!(budget.has_room_on("s3", "d1", 0.01), "bad amounts are ignored");
    }
}

/// Live counters behind Phase 6's "conflicts avoided" metric overlay —
/// turning the collision-prevention thesis into numbers on screen rather
/// than a claim. Everything here is a running total for one session's
/// lifetime (reset only by the session disappearing from the `Hub`), not a
/// rate, so the client renders them as-is.
#[derive(Clone, Default, Serialize)]
pub struct SessionMetrics {
    // Every CRDT merge applied (`apply_buffer_op`) is, by construction, an
    // edit that landed without clobbering a concurrent one — the mechanical
    // half of "conflicts avoided."
    pub merges_applied: u64,
    // Times the watcher's reply was anything other than a bare "OK" — a
    // real divergence from the blueprint caught before it reached a silent
    // overwrite. The logical half of "conflicts avoided."
    pub divergences_caught: u64,
    // Times a save landed outside the saver's assigned lane per the
    // blueprint's "## Work Split" section (see `agent::parse_work_split`).
    pub lane_warnings: u64,
    // Times an agent backed off because another agent was already changing
    // the same definition — the agent-vs-agent half of "conflicts avoided."
    pub agent_collisions: u64,
    pub llm_calls: u64,
    // Sum of `agent::estimate_cost_usd` across every call this session has
    // made — approximate by construction (see that function's doc comment),
    // not a substitute for the real Anthropic invoice.
    pub estimated_cost_usd: f64,
    // What this session has used of the shared AI key today, and the daily
    // cap it stops at, so people can see how close they are.
    #[serde(default)]
    pub spent_today_usd: f64,
    #[serde(default)]
    pub daily_cap_usd: f64,
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn add_peer(&self, session_id: &str, user_id: &str) -> PeerConnection {
        self.add_connection(session_id, user_id, false).await
    }

    /// A connection that only looks in (see `Subscriber::watcher`): it gets
    /// what everyone gets, but the person isn't counted as here because of
    /// it, and closing it isn't them leaving.
    pub async fn add_watcher(&self, session_id: &str, user_id: &str) -> PeerConnection {
        self.add_connection(session_id, user_id, true).await
    }

    async fn add_connection(&self, session_id: &str, user_id: &str, watcher: bool) -> PeerConnection {
        let mut map = self.inner.write().await;
        let channel = map
            .entry(session_id.to_string())
            .or_insert_with(|| SessionChannel {
                subscribers: std::sync::Mutex::new(Vec::new()),
                peers: HashSet::new(),
                connections: HashMap::new(),
                history: Vec::new(),
                blueprint: String::new(),
                files: HashMap::new(),
                file_order: Vec::new(),
                symbols: HashMap::new(),
                buffers: HashMap::new(),
                main_branch: None,
                branch_files: HashMap::new(),
                told_full: false,
                next_replica_id: clock::ReplicaId::FIRST_COLLAB_ID.as_u16(),
                presence: HashMap::new(),
                total_messages: 0,
                last_seen_total_messages: HashMap::new(),
                last_activity: Instant::now(),
                agent_steps: std::collections::VecDeque::new(),
                agent_runs: std::collections::VecDeque::new(),
                step_rate: HashMap::new(),
                replica_authors: HashMap::new(),
                agent_edits: HashSet::new(),
                change_bases: HashMap::new(),
                edit_sequence: HashMap::new(),
                changes: HashMap::new(),
                digest: String::new(),
                digest_through_id: 0,
                tasks: TaskBoard::default(),
                agent_activity: HashMap::new(),
                track: HashMap::new(),
                track_commits: HashMap::new(),
                track_work: HashMap::new(),
                claims: HashMap::new(),
            });
        if !watcher {
            channel.peers.insert(user_id.to_string());
            *channel.connections.entry(user_id.to_string()).or_insert(0) += 1;
        }
        channel.last_activity = Instant::now();
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let pending = Arc::new(AtomicUsize::new(0));
        if let Ok(mut subscribers) = channel.subscribers.lock() {
            subscribers.push(Subscriber {
                branch: String::new(),
                share_across: true,
                id,
                user_id: user_id.to_string(),
                tx,
                pending: pending.clone(),
                patches: false,
                watcher,
            });
        }
        PeerConnection { id, rx, pending }
    }

    /// Whether this connection only looks in.
    pub async fn is_watcher(&self, session_id: &str, connection_id: u64) -> bool {
        let map = self.inner.read().await;
        map.get(session_id)
            .and_then(|channel| {
                let subscribers = channel.subscribers.lock().ok()?;
                subscribers.iter().find(|subscriber| subscriber.id == connection_id).map(|subscriber| subscriber.watcher)
            })
            .unwrap_or(false)
    }

    /// Sends to the places `user_id` works from (their computer), not to
    /// their watchers. Returns whether any took it.
    pub async fn send_to_workplaces(&self, session_id: &str, user_id: &str, value: &serde_json::Value) -> bool {
        let message = Message::Text(value.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return false;
        };
        let Ok(subscribers) = channel.subscribers.lock() else {
            return false;
        };
        let mut delivered = false;
        for subscriber in subscribers.iter().filter(|subscriber| subscriber.user_id == user_id && !subscriber.watcher) {
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            delivered |= subscriber.tx.send(message.clone()).is_ok();
        }
        delivered
    }

    /// The sessions `user_id`'s computer is in right now, the one last
    /// active first.
    pub async fn workplace_sessions(&self, user_id: &str) -> Vec<String> {
        let map = self.inner.read().await;
        let mut found: Vec<(Instant, String)> = map
            .iter()
            .filter(|(_, channel)| {
                channel
                    .subscribers
                    .lock()
                    .is_ok_and(|subscribers| subscribers.iter().any(|subscriber| subscriber.user_id == user_id && !subscriber.watcher))
            })
            .map(|(session_id, channel)| (channel.last_activity, session_id.clone()))
            .collect();
        found.sort_by(|left, right| right.0.cmp(&left.0));
        found.into_iter().map(|(_, session_id)| session_id).collect()
    }

    /// Sends to the connections of `user_id` that only look in (their
    /// phone), not to their computer. Returns whether any took it.
    pub async fn send_to_watchers(&self, session_id: &str, user_id: &str, value: &serde_json::Value) -> bool {
        let message = Message::Text(value.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return false;
        };
        let Ok(subscribers) = channel.subscribers.lock() else {
            return false;
        };
        let mut delivered = false;
        for subscriber in subscribers.iter().filter(|subscriber| subscriber.user_id == user_id && subscriber.watcher) {
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            delivered |= subscriber.tx.send(message.clone()).is_ok();
        }
        delivered
    }

    /// Marks one connection as able to apply file patches.
    pub async fn set_patches(&self, session_id: &str, connection_id: u64, patches: bool) {
        let map = self.inner.read().await;
        if let Some(channel) = map.get(session_id)
            && let Ok(mut subscribers) = channel.subscribers.lock()
            && let Some(subscriber) = subscribers.iter_mut().find(|subscriber| subscriber.id == connection_id)
        {
            subscriber.patches = patches;
        }
    }

    /// Records the git branch one connection is on and returns its lane and
    /// the session's main branch. The first branch reported becomes the main
    /// lane's.
    pub async fn set_branch(
        &self,
        session_id: &str,
        connection_id: u64,
        branch: &str,
        share_across: Option<bool>,
    ) -> (Lane, Option<String>) {
        let branch = clean_branch(branch);
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return (Lane::Main, None);
        };
        if channel.main_branch.is_none() && !branch.is_empty() {
            channel.main_branch = Some(branch.clone());
        }
        if let Ok(mut subscribers) = channel.subscribers.lock()
            && let Some(subscriber) = subscribers.iter_mut().find(|subscriber| subscriber.id == connection_id)
        {
            subscriber.branch = branch.clone();
            if let Some(share_across) = share_across {
                subscriber.share_across = share_across;
            }
        }
        (lane_for(channel.main_branch.as_deref(), &branch), channel.main_branch.clone())
    }

    /// The lane one connection syncs files in.
    pub async fn lane(&self, session_id: &str, connection_id: u64) -> Lane {
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return Lane::Main;
        };
        let branch = channel
            .subscribers
            .lock()
            .ok()
            .and_then(|subscribers| subscribers.iter().find(|subscriber| subscriber.id == connection_id).map(|subscriber| subscriber.branch.clone()))
            .unwrap_or_default();
        lane_for(channel.main_branch.as_deref(), &branch)
    }

    /// Who is on which branch, for everyone's People list.
    pub async fn branches(&self, session_id: &str) -> (Option<String>, Vec<(String, String)>) {
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return (None, Vec::new());
        };
        let mut members: Vec<(String, String)> = channel
            .subscribers
            .lock()
            .map(|subscribers| subscribers.iter().map(|subscriber| (subscriber.user_id.clone(), subscriber.branch.clone())).collect())
            .unwrap_or_default();
        members.sort();
        members.dedup_by(|a, b| a.0 == b.0);
        (channel.main_branch.clone(), members)
    }

    pub async fn get_file_in(&self, session_id: &str, lane: &Lane, path: &str) -> Option<String> {
        match lane {
            Lane::Main => self.get_file(session_id, path).await,
            Lane::Branch(branch) => {
                let map = self.inner.read().await;
                map.get(session_id)?.branch_files.get(branch)?.get(path).cloned()
            }
        }
    }

    /// Whether the session can take `path` as one more file of `bytes`. A
    /// file it already holds always can be updated. `Err(true)` the first
    /// time it can't, `Err(false)` after that, so the sender hears it once.
    ///
    /// Every shared file is held in memory for as long as the session is
    /// live, about twice its size: without a ceiling, one team sharing a
    /// very large repository would take the server away from everyone.
    pub async fn room_for_file(&self, session_id: &str, lane: &Lane, path: &str, bytes: usize) -> Result<(), bool> {
        let (most_files, most_bytes) = session_ceiling();
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return Ok(());
        };
        let files = match lane {
            Lane::Main => Some(&channel.files),
            Lane::Branch(branch) => channel.branch_files.get(branch),
        };
        let full = files.is_some_and(|files| {
            !files.contains_key(path)
                && (files.len() >= most_files
                    // Small sessions, nearly all of them, are never added up.
                    || (files.len() >= 1_000 && files.values().map(String::len).sum::<usize>() + bytes > most_bytes))
        });
        if !full {
            return Ok(());
        }
        Err(!std::mem::replace(&mut channel.told_full, true))
    }

    pub async fn save_file_in(&self, session_id: &str, lane: &Lane, path: String, content: String) {
        match lane {
            Lane::Main => self.save_file(session_id, path, content).await,
            Lane::Branch(branch) => {
                let mut map = self.inner.write().await;
                if let Some(channel) = map.get_mut(session_id) {
                    channel.branch_files.entry(branch.clone()).or_default().insert(path, content);
                    channel.last_activity = Instant::now();
                }
            }
        }
    }

    /// Drops the live session: its owner ended it. Each connection's queue
    /// is closed behind what it was already sent.
    pub async fn end_session(&self, session_id: &str) {
        self.inner.write().await.remove(session_id);
    }

    /// Takes a file out of one lane: it no longer goes to people catching
    /// up, and the next checkpoint is taken without it.
    pub async fn remove_file_in(&self, session_id: &str, lane: &Lane, path: &str) {
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return;
        };
        // Nobody is on a file that is gone.
        channel.presence.retain(|_, on| on != path);
        match lane {
            Lane::Main => {
                channel.files.remove(path);
                channel.symbols.remove(path);
                channel.buffers.remove(path);
                channel.changes.remove(path);
                channel.file_order.retain(|existing| existing != path);
            }
            Lane::Branch(branch) => {
                if let Some(files) = channel.branch_files.get_mut(branch) {
                    files.remove(path);
                }
            }
        }
        channel.last_activity = Instant::now();
    }

    /// Sends `value` to everyone whose files are in `lane`, the sender included.
    pub async fn broadcast_in_lane(&self, session_id: &str, lane: &Lane, value: &serde_json::Value) {
        self.broadcast_in_lane_except(session_id, lane, None, value).await;
    }

    /// Sends `value` to everyone whose files are in `lane`, but for one
    /// connection: the one that sent it, which has it already.
    pub async fn broadcast_in_lane_except(&self, session_id: &str, lane: &Lane, except: Option<u64>, value: &serde_json::Value) {
        let message = Message::Text(value.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return;
        };
        let main_branch = channel.main_branch.clone();
        let Ok(mut subscribers) = channel.subscribers.lock() else {
            return;
        };
        subscribers.retain(|subscriber| {
            if Some(subscriber.id) == except || lane_for(main_branch.as_deref(), &subscriber.branch) != *lane {
                return true;
            }
            if subscriber.pending.load(Ordering::Relaxed) >= MAX_PENDING_PER_CONNECTION {
                eprintln!("ws: dropping a stalled connection in session {session_id}");
                return false;
            }
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            subscriber.tx.send(message.clone()).is_ok()
        });
    }

    /// Every synced file in one lane, for someone catching up.
    pub async fn files_in(&self, session_id: &str, lane: &Lane) -> HashMap<String, String> {
        match lane {
            Lane::Main => self.get_all_files(session_id).await,
            Lane::Branch(branch) => {
                let map = self.inner.read().await;
                map.get(session_id).and_then(|channel| channel.branch_files.get(branch).cloned()).unwrap_or_default()
            }
        }
    }

    /// Just these files of one lane. Someone catching up asks for a few
    /// hundred files at a time: copying the whole session for each request
    /// (hundreds of megabytes in a big one, dozens of times over) left the
    /// server with no memory and the newcomer waiting.
    pub async fn some_files_in(&self, session_id: &str, lane: &Lane, paths: &[&str]) -> HashMap<String, String> {
        let map = self.inner.read().await;
        let files = map.get(session_id).and_then(|channel| match lane {
            Lane::Main => Some(&channel.files),
            Lane::Branch(branch) => channel.branch_files.get(branch),
        });
        let Some(files) = files else {
            return HashMap::new();
        };
        paths.iter().filter_map(|path| files.get_key_value(*path).map(|(path, content)| (path.clone(), content.clone()))).collect()
    }

    /// Sends a saved file to the connections in `lane` (as a patch to those
    /// that apply patches) and `elsewhere` to everyone on another branch:
    /// the change as context, which they never write into their files.
    pub async fn broadcast_file_in(
        &self,
        session_id: &str,
        sender_connection: u64,
        lane: &Lane,
        full: &serde_json::Value,
        patch: Option<&serde_json::Value>,
        elsewhere: &serde_json::Value,
    ) {
        let full = Message::Text(full.to_string().into());
        let patch = patch.map(|patch| Message::Text(patch.to_string().into()));
        let elsewhere = Message::Text(elsewhere.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return;
        };
        let main_branch = channel.main_branch.clone();
        let Ok(mut subscribers) = channel.subscribers.lock() else {
            return;
        };
        let sender_shares = subscribers
            .iter()
            .find(|subscriber| subscriber.id == sender_connection)
            .is_none_or(|subscriber| subscriber.share_across);
        subscribers.retain(|subscriber| {
            if subscriber.pending.load(Ordering::Relaxed) >= MAX_PENDING_PER_CONNECTION {
                eprintln!("ws: dropping a stalled connection in session {session_id}");
                return false;
            }
            let other_lane = lane_for(main_branch.as_deref(), &subscriber.branch) != *lane;
            // Across branches only when both people share across branches.
            if other_lane && !(sender_shares && subscriber.share_across) {
                return true;
            }
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            let message = if other_lane {
                elsewhere.clone()
            } else {
                match &patch {
                    Some(patch) if subscriber.patches => patch.clone(),
                    _ => full.clone(),
                }
            };
            subscriber.tx.send(message).is_ok()
        });
    }

    /// Sends a saved file to everyone in the session: as a patch to
    /// connections that apply patches, as the whole file to the rest.
    pub async fn broadcast_file(&self, session_id: &str, full: &serde_json::Value, patch: Option<&serde_json::Value>) {
        let Some(patch) = patch else {
            return self.broadcast(session_id, full).await;
        };
        let full = Message::Text(full.to_string().into());
        let patch = Message::Text(patch.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return;
        };
        let Ok(mut subscribers) = channel.subscribers.lock() else {
            return;
        };
        subscribers.retain(|subscriber| {
            if subscriber.pending.load(Ordering::Relaxed) >= MAX_PENDING_PER_CONNECTION {
                eprintln!("ws: dropping a stalled connection in session {session_id}");
                return false;
            }
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            let message = if subscriber.patches { patch.clone() } else { full.clone() };
            subscriber.tx.send(message).is_ok()
        });
    }

    /// Stops delivering to one closed connection.
    pub async fn unsubscribe(&self, session_id: &str, connection_id: u64) {
        let map = self.inner.read().await;
        if let Some(channel) = map.get(session_id)
            && let Ok(mut subscribers) = channel.subscribers.lock()
        {
            subscribers.retain(|subscriber| subscriber.id != connection_id);
        }
        // Half of a document it was sending is of no use now.
        if let Ok(mut pending) = self.blob_parts.lock() {
            pending.remove(&connection_id);
        }
    }

    /// Sends `value` to one connection, in order with what else it is sent.
    pub async fn send_to_connection(&self, session_id: &str, connection_id: u64, value: &serde_json::Value) -> bool {
        let message = Message::Text(value.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return false;
        };
        let Ok(subscribers) = channel.subscribers.lock() else {
            return false;
        };
        match subscribers.iter().find(|subscriber| subscriber.id == connection_id) {
            Some(subscriber) => {
                subscriber.pending.fetch_add(1, Ordering::Relaxed);
                subscriber.tx.send(message).is_ok()
            }
            None => false,
        }
    }

    /// Takes one part of a document or picture too big for one message.
    /// Parts come in order, one file at a time per connection; anything
    /// else drops what was gathered, and the rest of that file is ignored.
    pub fn take_blob_part(&self, connection_id: u64, path: &str, hash: &str, index: usize, total: usize, data: &str) -> BlobPart {
        let broken = || BlobPart::Refused(format!("Not shared: {path} didn't arrive whole."));
        let Ok(mut pending) = self.blob_parts.lock() else {
            return broken();
        };
        if index == 0 {
            pending.remove(&connection_id);
            if let Some(reason) = blob_path_refusal(path) {
                return BlobPart::Refused(reason);
            }
            if !(2..=MAX_BLOB_PARTS).contains(&total) {
                return broken();
            }
            pending.insert(
                connection_id,
                PendingBlob { path: path.to_string(), hash: hash.to_string(), total, next: 0, data: String::new() },
            );
        }
        // Parts of a file already refused: said once, not once per part.
        let Some(blob) = pending.get_mut(&connection_id) else {
            return BlobPart::More;
        };
        if blob.path != path || blob.hash != hash || blob.total != total || blob.next != index {
            pending.remove(&connection_id);
            return broken();
        }
        if blob.data.len() + data.len() > MAX_BLOB_CHARS {
            pending.remove(&connection_id);
            return BlobPart::Refused(format!("Not shared: {path} is larger than {} MB.", megabytes(MAX_BLOB_CHARS)));
        }
        if data.is_empty() || !is_base64(data) {
            pending.remove(&connection_id);
            return broken();
        }
        blob.data.push_str(data);
        blob.next += 1;
        if blob.next < blob.total {
            return BlobPart::More;
        }
        match pending.remove(&connection_id) {
            Some(blob) => BlobPart::Whole(blob.data),
            None => broken(),
        }
    }

    pub fn chat_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        match self.chat_locks.lock() {
            Ok(mut locks) => locks.entry(session_id.to_string()).or_default().clone(),
            // A poisoned map only means another thread panicked mid-insert;
            // a fresh lock still keeps this caller's own ordering correct.
            Err(_) => Arc::default(),
        }
    }

    /// Marks `user_id` as no longer connected to `session_id`. Deliberately
    /// does **not** tear down the `SessionChannel` even once `peers` is
    /// empty — Phase 7 requires chat history/files/blueprint to survive
    /// everyone disconnecting and later rejoining, and chat history has no
    /// durable copy outside this in-memory channel (files/blueprint do, via
    /// `checkpoint.rs`, but only on a 5-minute cadence). The tradeoff is an
    /// abandoned session's state living in memory indefinitely until the
    /// process restarts; a real TTL-based eviction for long-dead sessions is
    /// a follow-up this pass doesn't cover, not something this fixes.
    /// Closes one of `user_id`'s connections. Returns whether it was their
    /// last, i.e. whether they've actually left; only then is their presence,
    /// agent status and claims cleared.
    pub async fn remove_peer(&self, session_id: &str, user_id: &str) -> bool {
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return true;
        };
        let remaining = channel.connections.get(user_id).copied().unwrap_or(1).saturating_sub(1);
        if remaining > 0 {
            channel.connections.insert(user_id.to_string(), remaining);
            return false;
        }
        channel.connections.remove(user_id);
        {
            channel.peers.remove(user_id);
            channel.presence.remove(user_id);
            channel.agent_activity.remove(user_id);
            channel.track.remove(user_id);
            channel.track_commits.remove(user_id);
            channel.track_work.remove(user_id);
            channel.claims.remove(user_id);
            channel
                .last_seen_total_messages
                .insert(user_id.to_string(), channel.total_messages);
        }
        true
    }

    pub async fn peer_ids(&self, session_id: &str) -> Vec<String> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.peers.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn broadcast(&self, session_id: &str, value: &serde_json::Value) {
        let message = Message::Text(value.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return;
        };
        let Ok(mut subscribers) = channel.subscribers.lock() else {
            return;
        };
        subscribers.retain(|subscriber| {
            if subscriber.pending.load(Ordering::Relaxed) >= MAX_PENDING_PER_CONNECTION {
                eprintln!("ws: dropping a stalled connection in session {session_id}");
                return false;
            }
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            // A send only fails once the socket's task has ended.
            subscriber.tx.send(message.clone()).is_ok()
        });
    }

    /// Sends to one user's connections only (all of them, if they have
    /// several). Returns whether any connection took it.
    pub async fn send_to_user(&self, session_id: &str, user_id: &str, value: &serde_json::Value) -> bool {
        let message = Message::Text(value.to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return false;
        };
        let Ok(subscribers) = channel.subscribers.lock() else {
            return false;
        };
        let mut delivered = false;
        for subscriber in subscribers.iter().filter(|subscriber| subscriber.user_id == user_id) {
            subscriber.pending.fetch_add(1, Ordering::Relaxed);
            delivered |= subscriber.tx.send(message.clone()).is_ok();
        }
        delivered
    }

    /// Tells `user_id`'s other connections to this session that it moved to
    /// the one with id `keep`, and drops them: each closes once that message
    /// is sent. Returns how many were moved out.
    pub async fn move_out_others(&self, session_id: &str, user_id: &str, keep: u64) -> usize {
        let message = Message::Text(json!({"type": "moved_elsewhere"}).to_string().into());
        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return 0;
        };
        let Ok(mut subscribers) = channel.subscribers.lock() else {
            return 0;
        };
        let before = subscribers.len();
        subscribers.retain(|subscriber| {
            if subscriber.user_id == user_id && subscriber.id != keep && !subscriber.watcher {
                subscriber.pending.fetch_add(1, Ordering::Relaxed);
                subscriber.tx.send(message.clone()).ok();
                false
            } else {
                true
            }
        });
        before - subscribers.len()
    }

    /// Appends to the session's chat history, dropping the oldest entries
    /// once it exceeds `CHAT_HISTORY_CAP`. A no-op if the session has no
    /// active channel (e.g. it was just torn down).
    pub async fn push_chat_message(&self, session_id: &str, message: ChatMessage) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            channel.history.push(message);
            channel.total_messages += 1;
            channel.last_activity = Instant::now();
            let len = channel.history.len();
            if len > CHAT_HISTORY_CAP {
                channel.history.drain(0..len - CHAT_HISTORY_CAP);
            }
        }
    }

    /// Fills an empty in-memory history (a fresh process, or a channel that
    /// was evicted) from the durable copy, so agent prompts and catch-up
    /// digests see the discussion that happened before.
    pub async fn seed_history_if_empty(&self, session_id: &str, messages: Vec<ChatMessage>) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id)
            && channel.history.is_empty()
        {
            channel.history = messages;
        }
    }

    /// The same, for one chat of the session ("" is the first one).
    pub async fn recent_chat_history_in(&self, session_id: &str, chat_id: &str, limit: usize) -> Vec<ChatMessage> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| {
                let mut recent: Vec<ChatMessage> =
                    channel.history.iter().rev().filter(|message| message.chat_id == chat_id).take(limit).cloned().collect();
                recent.reverse();
                recent
            })
            .unwrap_or_default()
    }

    /// Returns up to the last `limit` chat messages for the session, oldest first.
    pub async fn recent_chat_history(&self, session_id: &str, limit: usize) -> Vec<ChatMessage> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| {
                let start = channel.history.len().saturating_sub(limit);
                channel.history[start..].to_vec()
            })
            .unwrap_or_default()
    }

    /// Returns an empty string if the session has no active channel or no
    /// blueprint has been generated yet.
    pub async fn get_blueprint(&self, session_id: &str) -> String {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.blueprint.clone())
            .unwrap_or_default()
    }

    /// A no-op if the session has no active channel (e.g. it was just torn down).
    pub async fn set_blueprint(&self, session_id: &str, content: String) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            channel.blueprint = content;
        }
    }

    /// Stores the latest synced content for a path, overwriting any previous
    /// version, and moves it to the front of the recency order. A no-op if
    /// the session has no active channel.
    pub async fn save_file(&self, session_id: &str, path: String, content: String) {
        // Parsed *before* taking the write lock — tree-sitter is a CPU-bound
        // parse that can take real time on a large file, and holding the
        // single lock that every session on the server shares while it runs
        // would stall every other session's unrelated operations behind
        // this one file's parse. See `apply_buffer_op` for the same fix on
        // the much hotter per-keystroke path.
        let new_symbols = symbols::extract_symbols(&path, &content);
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            channel.symbols.insert(path.clone(), new_symbols);
            channel.files.insert(path.clone(), content);
            channel.file_order.retain(|existing| existing != &path);
            channel.file_order.insert(0, path);
            channel.last_activity = Instant::now();
        }
    }

    /// Returns the previously synced content for a single path, if any —
    /// used to diff against a new save instead of resending the whole file.
    pub async fn get_file(&self, session_id: &str, path: &str) -> Option<String> {
        let map = self.inner.read().await;
        map.get(session_id)?.files.get(path).cloned()
    }

    /// Returns every synced file in the session (path -> content). Used for
    /// an explicit, deliberate snapshot (an "accept this state" action), not
    /// per-request LLM context — unlike `relevant_files`, this is
    /// intentionally uncapped, since a snapshot that silently dropped files
    /// would be a correctness bug, not a cost optimization.
    pub async fn get_all_files(&self, session_id: &str) -> HashMap<String, String> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.files.clone())
            .unwrap_or_default()
    }

    /// Snapshots every currently-active session with at least one synced
    /// file — the input to the periodic auto-checkpoint sweep (see
    /// `agent::run_checkpoint_sweep`). A session with no files yet has
    /// nothing worth checkpointing, so it's left out rather than writing an
    /// empty snapshot row.
    pub async fn active_session_snapshots(&self) -> Vec<(String, HashMap<String, String>, String)> {
        let map = self.inner.read().await;
        map.iter()
            .filter(|(_, channel)| !channel.files.is_empty())
            .map(|(session_id, channel)| {
                (
                    session_id.clone(),
                    channel.files.clone(),
                    channel.blueprint.clone(),
                )
            })
            .collect()
    }

    /// Records that `user_id` currently has `path` open — Phase 4 presence.
    /// An empty path means they closed it and are on no file now.
    /// A no-op if the session has no active channel.
    pub async fn set_presence(&self, session_id: &str, user_id: &str, path: String) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            if path.is_empty() {
                channel.presence.remove(user_id);
            } else {
                channel.presence.insert(user_id.to_string(), path);
            }
        }
    }

    /// Returns the current user_id -> open-path map for the session, for
    /// seeding a (re)joining client's presence list immediately instead of
    /// waiting to observe each peer's next `file_open`.
    pub async fn get_presence(&self, session_id: &str) -> HashMap<String, String> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.presence.clone())
            .unwrap_or_default()
    }

    /// (See `name_catch_up_lines` for how ids become names.)
    /// Builds a short digest of chat activity `user_id` missed while
    /// disconnected — Phase 7's async catch-up. Deliberately a cheap,
    /// deterministic summary (who said what, most recent first) rather than
    /// an LLM call: it's generated on every (re)join, which would otherwise
    /// mean paying for a summarization call just to greet someone, for
    /// information already sitting right there in `history`. Returns `None`
    /// when there's nothing to report: a first-time join (no prior
    /// disconnect recorded) or no messages happened during the gap.
    pub async fn catch_up_digest(&self, session_id: &str, user_id: &str) -> Option<String> {
        const MAX_DIGEST_MESSAGES: usize = 5;

        let map = self.inner.read().await;
        let channel = map.get(session_id)?;
        let last_seen = *channel.last_seen_total_messages.get(user_id)?;
        let count = channel.total_messages.saturating_sub(last_seen);
        if count == 0 {
            return None;
        }
        // `count` is how many messages were actually missed, by the stable
        // counter — but `history` itself is capped and left-drained (see
        // `push_chat_message`), so if more was missed than the cap retained,
        // this can only show the tail end that's still in memory. That's an
        // honest degradation (show what's left of what was missed), not the
        // silent-wrong-messages bug a drained vec index would produce.
        let available = (count as usize).min(channel.history.len());
        let missed = &channel.history[channel.history.len() - available..];
        let recent = missed
            .iter()
            .rev()
            .take(MAX_DIGEST_MESSAGES)
            .rev()
            .map(|message| match (&message.author, message.sender.starts_with("AI (")) {
                // A teammate's AI answer: whose AI it was.
                (Some(author), true) => format!("[{author}'s AI] {}", message.text),
                _ => format!("[{}] {}", message.sender, message.text),
            });
        let noun = if count == 1 { "message" } else { "messages" };
        Some(format!(
            "{count} {noun} while you were away:\n{}",
            recent.collect::<Vec<_>>().join("\n")
        ))
    }

    /// Bulk-seeds a session's files/symbols directly (bypassing the CRDT
    /// path, the same way `restore_file` does) — used only to rehydrate a
    /// freshly-created, still-empty channel, main lane and branch lanes,
    /// from what was stored before a server restart (see `rehydrate_session`). A
    /// no-op if the channel already has files, so it can never clobber live
    /// state with a stale checkpoint.
    pub async fn seed_files_if_empty(
        &self,
        session_id: &str,
        files: HashMap<String, String>,
        branch_files: HashMap<String, HashMap<String, String>>,
        blueprint: String,
    ) {
        // Parsed before the lock, same reason as `save_file` — and more
        // pressing here, since this can be N files' worth of parsing in one
        // go (a whole checkpoint's snapshot) rather than just one.
        // (A session filled with what an install left behind, before such
        // files were turned away, comes back without it.)
        let parsed: Vec<(String, String, Vec<symbols::Symbol>)> = files
            .into_iter()
            .filter(|(path, _)| !crate::guard::is_build_leftover(path))
            .map(|(path, content)| {
                let path_symbols = symbols::extract_symbols(&path, &content);
                (path, content, path_symbols)
            })
            .collect();

        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id)
            && channel.files.is_empty()
            && channel.branch_files.is_empty()
        {
            for (path, content, path_symbols) in parsed {
                channel.symbols.insert(path.clone(), path_symbols);
                channel.file_order.push(path.clone());
                channel.files.insert(path, content);
            }
            for (branch, mut files) in branch_files {
                files.retain(|path, _| !crate::guard::is_build_leftover(path));
                if !files.is_empty() {
                    channel.branch_files.insert(branch, files);
                }
            }
            if channel.blueprint.is_empty() {
                channel.blueprint = blueprint;
            }
        }
    }

    /// Whether the live session holds any file, in any lane. (Asked on every
    /// join, so it copies nothing.)
    pub async fn has_files(&self, session_id: &str) -> bool {
        let map = self.inner.read().await;
        map.get(session_id).is_some_and(|channel| !channel.files.is_empty() || channel.branch_files.values().any(|files| !files.is_empty()))
    }

    /// Overwrites a file's content directly, without going through the CRDT
    /// buffer — used only by `restore_plan` to apply a snapshot, which is a
    /// deliberate, infrequent, single-actor action where last-write-wins is
    /// the *intended* semantics (the whole point is "make this the new
    /// current state"), not the accidental-data-loss case ordinary
    /// concurrent edits need the CRDT path to avoid. Also drops any CRDT
    /// buffer for the path, so the next edit re-joins fresh from the
    /// restored text instead of merging against now-stale CRDT history.
    pub async fn restore_file(&self, session_id: &str, path: String, content: String) {
        // See `save_file` — parsed before the lock, same reason.
        let new_symbols = symbols::extract_symbols(&path, &content);
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            channel.buffers.remove(&path);
            channel.symbols.insert(path.clone(), new_symbols);
            channel.files.insert(path.clone(), content);
            channel.file_order.retain(|existing| existing != &path);
            channel.file_order.insert(0, path);
            channel.last_activity = Instant::now();
        }
    }

    /// Bumps and returns the save generation for (session_id, path). The
    /// watcher debounce task spawned for this save compares its captured
    /// generation against the latest one after waiting out the debounce
    /// window; a mismatch means a newer save superseded it, so it skips the
    /// LLM call instead of running a stale check.
    pub async fn bump_watcher_generation(&self, session_id: &str, path: &str) -> u64 {
        let mut generations = self.watcher_generations.write().await;
        let key = (session_id.to_string(), path.to_string());
        let next = generations.get(&key).copied().unwrap_or(0) + 1;
        generations.insert(key, next);
        next
    }

    /// True if `generation` is still the latest recorded save for
    /// (session_id, path) — i.e. nothing newer arrived during the debounce wait.
    pub async fn is_current_watcher_generation(
        &self,
        session_id: &str,
        path: &str,
        generation: u64,
    ) -> bool {
        let generations = self.watcher_generations.read().await;
        let key = (session_id.to_string(), path.to_string());
        generations.get(&key).copied() == Some(generation)
    }

    /// Single-flight gate for blueprint regeneration. Returns true if the
    /// caller should start a job now; false means a job is already running
    /// for this session, and the trigger has been recorded so the running
    /// job reruns once more after it finishes instead of a second job
    /// starting concurrently.
    pub async fn try_start_blueprint_job(&self, session_id: &str) -> bool {
        let mut inflight = self.blueprint_inflight.write().await;
        if inflight.contains(session_id) {
            drop(inflight);
            self.blueprint_dirty
                .write()
                .await
                .insert(session_id.to_string());
            false
        } else {
            inflight.insert(session_id.to_string());
            true
        }
    }

    /// Call when a blueprint job finishes. Returns true if another trigger
    /// arrived while it was running, meaning the caller should run exactly
    /// one more job rather than piling one up per trigger received.
    pub async fn finish_blueprint_job(&self, session_id: &str) -> bool {
        self.blueprint_inflight.write().await.remove(session_id);
        self.blueprint_dirty.write().await.remove(session_id)
    }

    /// Single-flight gate for a triage run — same semantics as
    /// `try_start_blueprint_job`, independent state.
    pub async fn try_start_triage_job(&self, session_id: &str) -> bool {
        let mut inflight = self.triage_inflight.write().await;
        if inflight.contains(session_id) {
            drop(inflight);
            self.triage_dirty.write().await.insert(session_id.to_string());
            false
        } else {
            inflight.insert(session_id.to_string());
            true
        }
    }

    /// Call when a triage job finishes — same semantics as
    /// `finish_blueprint_job`.
    pub async fn finish_triage_job(&self, session_id: &str) -> bool {
        self.triage_inflight.write().await.remove(session_id);
        self.triage_dirty.write().await.remove(session_id)
    }

    /// Records one CRDT merge for the session's "conflicts avoided" metric
    /// and pushes the updated totals to every peer.
    /// Claims the `kind` job slot for the session; when it's already taken,
    /// records that one more run is wanted and returns false.
    pub async fn try_start_job(&self, session_id: &str, kind: &'static str) -> bool {
        let key = (session_id.to_string(), kind);
        let mut inflight = self.jobs_inflight.write().await;
        if inflight.contains(&key) {
            self.jobs_dirty.write().await.insert(key);
            return false;
        }
        inflight.insert(key);
        true
    }

    /// Releases the slot; true when another run was requested meanwhile.
    pub async fn finish_job(&self, session_id: &str, kind: &'static str) -> bool {
        let key = (session_id.to_string(), kind);
        self.jobs_inflight.write().await.remove(&key);
        self.jobs_dirty.write().await.remove(&key)
    }

    pub fn set_event_sink(&self, sink: crate::stats::EventSink) {
        let _ = self.event_sink.set(sink);
    }

    fn count_event(&self, session_id: &str, kind: &'static str) {
        if let Some(sink) = self.event_sink.get() {
            let _ = sink.send((session_id.to_string(), kind));
        }
    }

    pub async fn record_merge(&self, session_id: &str) {
        self.count_event(session_id, crate::stats::MERGE);
        self.update_metrics(session_id, |metrics| metrics.merges_applied += 1)
            .await;
    }

    /// Records one watcher-caught divergence from the blueprint.
    pub async fn record_divergence_caught(&self, session_id: &str) {
        self.count_event(session_id, crate::stats::DIVERGENCE);
        self.update_metrics(session_id, |metrics| metrics.divergences_caught += 1)
            .await;
    }

    /// Records one work-lane warning (a save landed outside its assigned owner's lane).
    pub async fn record_lane_warning(&self, session_id: &str) {
        self.count_event(session_id, crate::stats::LANE_WARNING);
        self.update_metrics(session_id, |metrics| metrics.lane_warnings += 1)
            .await;
    }

    pub async fn record_agent_collision(&self, session_id: &str) {
        self.count_event(session_id, crate::stats::AGENT_COLLISION);
        self.update_metrics(session_id, |metrics| metrics.agent_collisions += 1)
            .await;
    }

    /// Records one LLM call's estimated cost.
    pub async fn record_llm_call(&self, session_id: &str, cost_usd: f64) {
        self.ai_budget.record(session_id, cost_usd);
        self.update_metrics(session_id, |metrics| {
            metrics.llm_calls += 1;
            metrics.estimated_cost_usd += cost_usd;
        })
        .await;
    }

    /// Returns the session's current metric totals (zeroed if nothing has
    /// happened yet) — used to seed a (re)joining peer's snapshot so they
    /// don't see the overlay start from zero mid-session.
    pub async fn get_metrics(&self, session_id: &str) -> SessionMetrics {
        let mut metrics = self.metrics.read().await.get(session_id).cloned().unwrap_or_default();
        (metrics.spent_today_usd, metrics.daily_cap_usd) = self.ai_budget.status(session_id);
        metrics
    }

    /// Removes every session with zero currently-connected peers whose
    /// `last_activity` is older than `idle_threshold`, returning the
    /// evicted session ids (for logging). This is what keeps the Hub's
    /// memory bounded now that `remove_peer` no longer tears a channel down
    /// just because it's momentarily empty (needed for Phase 7 resume) —
    /// without it, every session ever touched across the server's whole
    /// uptime would accumulate in memory forever. Safe to call alongside
    /// anything else: a session can only be evicted while it has zero
    /// peers, so it can never race an active `apply_buffer_op`/chat/save
    /// call, which always comes from a currently-connected peer. Also
    /// clears the corresponding metrics/watcher-generation entries so
    /// *those* maps don't become their own slow leak in parallel.
    pub async fn evict_idle_sessions(&self, idle_threshold: Duration) -> Vec<String> {
        let evicted: Vec<String> = {
            let mut map = self.inner.write().await;
            let to_evict: Vec<String> = map
                .iter()
                .filter(|(_, channel)| channel.peers.is_empty() && channel.last_activity.elapsed() >= idle_threshold)
                .map(|(session_id, _)| session_id.clone())
                .collect();
            for session_id in &to_evict {
                map.remove(session_id);
            }
            to_evict
        };

        if !evicted.is_empty() {
            // `HashSet` lookup, not `Vec::contains` — `retain` below calls
            // this once per `watcher_generations` entry, so an O(n) lookup
            // here would make the whole cleanup O(sessions × generations)
            // at real scale (many evicted sessions, many tracked
            // (session, path) pairs across the server).
            let evicted_set: HashSet<&str> = evicted.iter().map(String::as_str).collect();
            let mut watcher_generations = self.watcher_generations.write().await;
            watcher_generations.retain(|(session_id, _), _| !evicted_set.contains(session_id.as_str()));
            let mut metrics = self.metrics.write().await;
            for session_id in &evicted {
                metrics.remove(session_id);
            }
            if let Ok(mut chat_locks) = self.chat_locks.lock() {
                chat_locks.retain(|session_id, _| !evicted_set.contains(session_id.as_str()));
            }
        }
        evicted
    }

    async fn update_metrics(&self, session_id: &str, update: impl FnOnce(&mut SessionMetrics)) {
        let snapshot = {
            let mut metrics = self.metrics.write().await;
            let entry = metrics.entry(session_id.to_string()).or_default();
            update(entry);
            (entry.spent_today_usd, entry.daily_cap_usd) = self.ai_budget.status(session_id);
            entry.clone()
        };
        self.broadcast(
            session_id,
            &json!({"type": "metrics_update", "metrics": snapshot}),
        )
        .await;
    }

    /// Ensures a CRDT buffer exists for `path` in this session (seeded from
    /// its current plain-text content, if any), assigns `user_id` a stable
    /// replica id for the session if it doesn't already have one, and
    /// returns both plus the buffer's current text — what a (re)joining
    /// client needs to construct a matching local buffer.
    ///
    /// Caveat: a client that joins after a buffer already has edit history
    /// only inherits the current *text*, not the fragment-level provenance
    /// of who originally wrote each pre-existing span. Every operation from
    /// this point forward — by this client or any other — merges with full
    /// CRDT correctness; only the exact boundary of text that existed before
    /// this join falls back to whichever edit landed last, rather than true
    /// provenance-preserving merge. A full fix needs wire-transferring the
    /// buffer's internal fragment snapshot, not just its text, which is a
    /// larger follow-up than this pass covers.
    /// Hands out a replica for `path`. Every join gets a fresh replica id —
    /// a reconnecting client starts its Lamport clock over, so reusing its
    /// old id would mint timestamps the buffer has already seen and its new
    /// edits would be dropped as duplicates. The reply carries the base text
    /// and full operation history (not just the visible text) so the joiner
    /// rebuilds the exact same CRDT state; offsets in later edits only line
    /// up if deleted fragments exist on both sides.
    pub async fn join_buffer(
        &self,
        session_id: &str,
        user_id: &str,
        path: &str,
    ) -> anyhow::Result<BufferJoin> {
        let mut map = self.inner.write().await;
        let channel = map
            .get_mut(session_id)
            .context("session has no active channel")?;

        let replica_id = clock::ReplicaId::new(channel.next_replica_id);
        channel.next_replica_id = channel
            .next_replica_id
            .checked_add(1)
            .context("session ran out of replica ids")?;
        channel
            .replica_authors
            .insert(replica_id.as_u16(), user_id.to_string());

        if !channel.buffers.contains_key(path) {
            let base_text = channel.files.get(path).cloned().unwrap_or_default();
            let buffer_id = text::BufferId::new(1).context("failed to construct buffer id")?;
            channel.buffers.insert(
                path.to_string(),
                text::Buffer::new(clock::ReplicaId::REMOTE_SERVER, buffer_id, base_text),
            );
        }

        let buffer = channel
            .buffers
            .get(path)
            .context("buffer missing right after insertion")?;
        let mut replica_ids = HashSet::new();
        let mut agent_edits = Vec::new();
        let operations = buffer
            .operations()
            .iter()
            .map(|(_, operation)| {
                if let text::Operation::Edit(edit) = operation {
                    let key = (edit.timestamp.replica_id.as_u16(), edit.timestamp.value);
                    replica_ids.insert(key.0);
                    if channel.agent_edits.contains(&key) {
                        agent_edits.push(key);
                    }
                }
                WireOperation::from(operation)
            })
            .collect();
        let replica_authors = replica_ids
            .into_iter()
            .filter_map(|replica_id| {
                let author = channel.replica_authors.get(&replica_id)?;
                Some((replica_id, author.clone()))
            })
            .collect();
        Ok(BufferJoin {
            replica_id,
            text: buffer.text(),
            base_text: buffer.base_text().to_string(),
            operations,
            replica_authors,
            agent_edits,
        })
    }

    /// Applies a remote operation to the session's server-side mirror buffer
    /// for `path` and refreshes the plain-text snapshot (`files`) to match,
    /// so the rest of the system (agent context, blueprint generation, the
    /// watcher) transparently sees the merged result. Returns false if the
    /// session or buffer doesn't exist yet — the caller should always
    /// `join_buffer` before sending operations.
    /// This is the hottest write path in the whole server — called on
    /// every merged keystroke, from every file, in every session. Its
    /// locking is split into two short critical sections specifically so
    /// the CPU-bound tree-sitter parse in the middle never runs while
    /// holding the lock: `self.inner` is one global `RwLock` shared by
    /// every session on the server, so a parse taking even a few
    /// milliseconds while holding it would stall unrelated operations in
    /// every *other* session behind this one file's merge — at thousands of
    /// concurrent editors, that turns a per-file cost into a server-wide one.
    /// Returns `None` when the op couldn't be applied, otherwise the file's
    /// updated change summary — itself `None` when the op only seeded an
    /// empty shared buffer with someone's existing copy, which isn't a change.
    pub async fn apply_buffer_op(
        &self,
        session_id: &str,
        path: &str,
        user_id: &str,
        origin: &str,
        operation: text::Operation,
    ) -> Option<Option<FileChange>> {
        let (merged_text, base_text, seeded, sequence) = {
            let mut map = self.inner.write().await;
            let channel = map.get_mut(session_id)?;
            if origin == ORIGIN_AGENT
                && let text::Operation::Edit(edit) = &operation
            {
                channel
                    .agent_edits
                    .insert((edit.timestamp.replica_id.as_u16(), edit.timestamp.value));
            }
            let buffer = channel.buffers.get_mut(path)?;
            // The first person to open a file nobody has shared yet fills
            // the empty shared buffer with their copy.
            let seeding = buffer.base_text().is_empty() && buffer.operations().is_empty();
            buffer.apply_ops([operation]);
            let merged_text = buffer.text();
            let base_text = if seeding {
                channel.change_bases.insert(path.to_string(), merged_text.clone());
                merged_text.clone()
            } else {
                channel
                    .change_bases
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| buffer.base_text().to_string())
            };
            let sequence = channel.edit_sequence.entry(path.to_string()).or_default();
            *sequence += 1;
            (merged_text, base_text, seeding, *sequence)
        };
        let (added, removed) = line_change_counts(&base_text, &merged_text);

        // No lock held across this — the whole point of splitting the
        // critical section. A concurrent merge to the same path can apply
        // in between, so the results below are only stored if no newer
        // merge has (`edit_sequence`); otherwise the newer merge's own
        // results, computed from newer text, win — an older merge storing
        // last would leave `files` one edit stale.
        let new_symbols = symbols::extract_symbols(path, &merged_text);

        let change = {
            let mut map = self.inner.write().await;
            let channel = map.get_mut(session_id)?;
            let is_newest = channel.edit_sequence.get(path) == Some(&sequence);
            if is_newest {
                channel.symbols.insert(path.to_string(), new_symbols);
                channel.files.insert(path.to_string(), merged_text);
            }
            channel.file_order.retain(|existing| existing != path);
            channel.file_order.insert(0, path.to_string());
            channel.last_activity = Instant::now();
            if seeded {
                None
            } else {
                let change = channel
                    .changes
                    .entry(path.to_string())
                    .or_insert_with(|| FileChange {
                        path: path.to_string(),
                        ..FileChange::default()
                    });
                if is_newest {
                    change.record(user_id, origin, added, removed);
                } else {
                    change.record(user_id, origin, change.added, change.removed);
                }
                Some(change.clone())
            }
        };
        self.record_merge(session_id).await;
        Some(change)
    }

    /// Records a whole-file save in the change summary. A share of an
    /// existing file only establishes its baseline; anything else (an agent
    /// writing a file, a peer pushing one) counts as a change against it,
    /// with a file the session has never seen counting as new.
    pub async fn record_file_save(
        &self,
        session_id: &str,
        path: &str,
        user_id: &str,
        origin: Option<&str>,
        previous_content: Option<&str>,
        content: &str,
    ) -> Option<FileChange> {
        let mut map = self.inner.write().await;
        let channel = map.get_mut(session_id)?;
        // Edits to a live buffer are counted as they arrive, but a buffer
        // that was only seeded (opened, never edited) has none: its Sync is
        // the change, or it never shows up in the session's change list.
        if channel.buffers.contains_key(path) && channel.changes.contains_key(path) {
            return None;
        }
        if origin == Some("share") {
            channel
                .change_bases
                .entry(path.to_string())
                .or_insert_with(|| content.to_string());
            return None;
        }
        let base = if channel.buffers.contains_key(path) {
            // Seeding set the baseline to the opener's own copy; measure
            // against what the team last had instead.
            let base = previous_content.unwrap_or_default().to_string();
            channel.change_bases.insert(path.to_string(), base.clone());
            base
        } else {
            channel
                .change_bases
                .entry(path.to_string())
                .or_insert_with(|| previous_content.unwrap_or_default().to_string())
                .clone()
        };
        let (added, removed) = line_change_counts(&base, content);
        let change = channel
            .changes
            .entry(path.to_string())
            .or_insert_with(|| FileChange {
                path: path.to_string(),
                ..FileChange::default()
            });
        change.record(user_id, normalized_origin(origin), added, removed);
        Some(change.clone())
    }

    pub async fn get_changes(&self, session_id: &str) -> Vec<FileChange> {
        let map = self.inner.read().await;
        let mut changes: Vec<FileChange> = map
            .get(session_id)
            .map(|channel| channel.changes.values().cloned().collect())
            .unwrap_or_default();
        changes.sort_by(|a, b| {
            let latest = |change: &FileChange| change.authors.first().map(|author| author.last_changed_at);
            latest(b).cmp(&latest(a)).then_with(|| a.path.cmp(&b.path))
        });
        changes
    }

    /// Restores a session's change list after a restart, unless changes
    /// have already been recorded since.
    pub async fn restore_changes(&self, session_id: &str, changes: Vec<FileChange>) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id)
            && channel.changes.is_empty()
        {
            channel.changes = changes
                .into_iter()
                .map(|change| (change.path.clone(), change))
                .collect();
        }
    }

    pub async fn get_digest(&self, session_id: &str) -> (String, i64) {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| (channel.digest.clone(), channel.digest_through_id))
            .unwrap_or_default()
    }

    /// Only moves forward, so a slow digest job can't overwrite a newer one.
    pub async fn set_digest(&self, session_id: &str, content: String, through_id: i64) -> bool {
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return false;
        };
        if through_id < channel.digest_through_id {
            return false;
        }
        channel.digest = content;
        channel.digest_through_id = through_id;
        true
    }

    pub async fn get_tasks(&self, session_id: &str) -> TaskBoard {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.tasks.clone())
            .unwrap_or_default()
    }

    pub async fn set_tasks(&self, session_id: &str, board: TaskBoard) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            channel.tasks = board;
        }
    }

    /// Applies `update` to the task board and returns the result, or `None`
    /// when there's no such session.
    pub async fn update_tasks<R>(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut TaskBoard) -> R,
    ) -> Option<(R, TaskBoard)> {
        let mut map = self.inner.write().await;
        let channel = map.get_mut(session_id)?;
        let result = update(&mut channel.tasks);
        Some((result, channel.tasks.clone()))
    }

    pub async fn set_agent_activity(&self, session_id: &str, user_id: &str, activity: Option<AgentActivity>) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id) {
            match activity {
                Some(activity) => {
                    channel.agent_activity.insert(user_id.to_string(), activity);
                }
                None => {
                    channel.agent_activity.remove(user_id);
                }
            }
        }
    }

    /// Replaces `user_id`'s claims, keeping any path another user already
    /// holds with that user, and returns everyone's claims.
    pub async fn set_claims(&self, session_id: &str, user_id: &str, claims: Vec<FileClaim>) -> Vec<FileClaim> {
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return Vec::new();
        };
        let held_by_others: Vec<&FileClaim> = channel
            .claims
            .iter()
            .filter(|(owner, _)| owner.as_str() != user_id)
            .flat_map(|(_, claims)| claims.iter())
            .collect();
        let mine: Vec<FileClaim> = claims
            .into_iter()
            .filter(|claim| !held_by_others.iter().any(|other| other.overlaps(claim)))
            .map(|claim| FileClaim {
                user_id: Some(user_id.to_string()),
                ..claim
            })
            .collect();
        channel.claims.insert(user_id.to_string(), mine);
        Self::all_claims(channel)
    }

    /// One agent asks for one piece of code before writing it. Requests are
    /// answered one at a time under the hub's lock, so of two agents asking
    /// for the same definition at the same moment only the first gets it.
    /// Granted: it's added to the asker's claims and everyone's claims come
    /// back to broadcast. Refused: the claim that holds it comes back.
    pub async fn request_claim(
        &self,
        session_id: &str,
        user_id: &str,
        claim: FileClaim,
    ) -> Result<Vec<FileClaim>, FileClaim> {
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            // No session to coordinate with: nothing can be in the way.
            return Ok(Vec::new());
        };
        if let Some(holder) = channel
            .claims
            .iter()
            .filter(|(owner, _)| owner.as_str() != user_id)
            .flat_map(|(_, claims)| claims.iter())
            .find(|other| other.overlaps(&claim))
        {
            return Err(holder.clone());
        }
        let mine = channel.claims.entry(user_id.to_string()).or_default();
        match mine.iter_mut().find(|held| held.path == claim.path && held.holder == claim.holder) {
            Some(held) if held.symbols.is_empty() || claim.symbols.is_empty() => held.symbols.clear(),
            Some(held) => {
                for symbol in claim.symbols {
                    if !held.symbols.contains(&symbol) {
                        held.symbols.push(symbol);
                    }
                }
            }
            None => mine.push(FileClaim { user_id: Some(user_id.to_string()), ..claim }),
        }
        Ok(Self::all_claims(channel))
    }

    pub async fn get_claims(&self, session_id: &str) -> Vec<FileClaim> {
        let map = self.inner.read().await;
        map.get(session_id).map(Self::all_claims).unwrap_or_default()
    }

    fn all_claims(channel: &SessionChannel) -> Vec<FileClaim> {
        let mut claims: Vec<FileClaim> = channel.claims.values().flatten().cloned().collect();
        claims.sort_by(|a, b| a.path.cmp(&b.path));
        claims
    }

    /// Records a shared agent step and returns it as broadcast, or `None` when
    /// the sender is over the rate limit.
    pub async fn record_agent_step(&self, session_id: &str, user_id: &str, step: serde_json::Value) -> Option<serde_json::Value> {
        let mut map = self.inner.write().await;
        let channel = map.get_mut(session_id)?;
        let now = Instant::now();
        let window = channel.step_rate.entry(user_id.to_string()).or_insert((now, 0));
        if now.duration_since(window.0) >= Duration::from_secs(1) {
            *window = (now, 0);
        }
        if window.1 >= MAX_AGENT_STEPS_PER_SECOND {
            return None;
        }
        window.1 += 1;
        channel.agent_steps.push_back(step.clone());
        while channel.agent_steps.len() > RECENT_AGENT_STEPS {
            channel.agent_steps.pop_front();
        }
        Some(step)
    }

    /// Starts or updates a run and returns it as it now stands, or `None` when
    /// the sender is over the rate limit or the update isn't allowed. A run's
    /// goal and start never change, and a finished run can't start again.
    pub async fn record_agent_run(&self, session_id: &str, mut run: AgentRun) -> Option<AgentRun> {
        let mut map = self.inner.write().await;
        let channel = map.get_mut(session_id)?;
        let now = Instant::now();
        let window = channel.step_rate.entry(run.user_id.clone()).or_insert((now, 0));
        if now.duration_since(window.0) >= Duration::from_secs(1) {
            *window = (now, 0);
        }
        if window.1 >= MAX_AGENT_STEPS_PER_SECOND {
            return None;
        }
        window.1 += 1;
        if let Some(index) = channel
            .agent_runs
            .iter()
            .position(|existing| existing.user_id == run.user_id && existing.run_id == run.run_id)
        {
            let mut existing = channel.agent_runs.remove(index)?;
            if existing.is_finished() && !run.is_finished() {
                channel.agent_runs.insert(index, existing);
                return None;
            }
            existing.status = run.status;
            existing.files = run.files;
            existing.summary = run.summary.or(existing.summary);
            existing.tokens = run.tokens.or(existing.tokens);
            existing.updated_at = run.updated_at;
            existing.remember |= run.remember;
            run = existing;
        }
        channel.agent_runs.push_back(run.clone());
        while channel.agent_runs.len() > RECENT_AGENT_RUNS {
            channel.agent_runs.pop_front();
        }
        Some(run)
    }

    /// Records a teammate's verdict on a finished run, replacing any earlier
    /// verdict of theirs. Nobody reviews their own agent's run.
    pub async fn review_agent_run(
        &self,
        session_id: &str,
        owner_id: &str,
        run_id: &str,
        review: RunReview,
    ) -> Result<AgentRun, &'static str> {
        let mut map = self.inner.write().await;
        let channel = map.get_mut(session_id).ok_or("no such session")?;
        let run = channel
            .agent_runs
            .iter_mut()
            .find(|run| run.user_id == owner_id && run.run_id == run_id)
            .ok_or("no such run")?;
        if run.user_id == review.reviewer_id {
            return Err("you can't review your own agent's run");
        }
        if !run.is_finished() {
            return Err("the run hasn't finished");
        }
        run.reviews.retain(|existing| existing.reviewer_id != review.reviewer_id);
        if review.verdict != VERDICT_WITHDRAWN {
            run.reviews.push(review);
        }
        Ok(run.clone())
    }

    pub async fn recent_agent_runs(&self, session_id: &str) -> Vec<AgentRun> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.agent_runs.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Restores remembered runs after a restart, unless live ones exist.
    pub async fn seed_agent_runs_if_empty(&self, session_id: &str, runs: Vec<AgentRun>) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id)
            && channel.agent_runs.is_empty()
        {
            channel.agent_runs = runs.into_iter().collect();
        }
    }

    /// Restores remembered steps after a restart, unless live ones exist.
    pub async fn seed_agent_steps_if_empty(&self, session_id: &str, steps: Vec<serde_json::Value>) {
        let mut map = self.inner.write().await;
        if let Some(channel) = map.get_mut(session_id)
            && channel.agent_steps.is_empty()
        {
            channel.agent_steps = steps.into_iter().collect();
        }
    }

    pub async fn recent_agent_steps(&self, session_id: &str) -> Vec<serde_json::Value> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.agent_steps.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Records how one person's copy compares with main. False when it is
    /// what was already known, so nothing needs telling.
    pub async fn set_track(
        &self,
        session_id: &str,
        user_id: &str,
        ahead: u32,
        behind: u32,
        commits: Option<[u32; 2]>,
        work: Option<BranchWork>,
    ) -> bool {
        let mut map = self.inner.write().await;
        let Some(channel) = map.get_mut(session_id) else {
            return false;
        };
        let files_changed = channel.track.insert(user_id.to_string(), [ahead, behind]) != Some([ahead, behind]);
        let commits_before = match commits {
            Some(commits) => channel.track_commits.insert(user_id.to_string(), commits),
            None => channel.track_commits.remove(user_id),
        };
        let work_before = match work.clone() {
            Some(work) => channel.track_work.insert(user_id.to_string(), work),
            None => channel.track_work.remove(user_id),
        };
        files_changed || commits_before != commits || work_before != work
    }

    pub async fn get_track_work(&self, session_id: &str) -> HashMap<String, BranchWork> {
        let map = self.inner.read().await;
        map.get(session_id).map(|channel| channel.track_work.clone()).unwrap_or_default()
    }

    pub async fn get_track_commits(&self, session_id: &str) -> HashMap<String, [u32; 2]> {
        let map = self.inner.read().await;
        map.get(session_id).map(|channel| channel.track_commits.clone()).unwrap_or_default()
    }

    pub async fn get_track(&self, session_id: &str) -> HashMap<String, [u32; 2]> {
        let map = self.inner.read().await;
        map.get(session_id).map(|channel| channel.track.clone()).unwrap_or_default()
    }

    pub async fn get_agent_activity(&self, session_id: &str) -> HashMap<String, AgentActivity> {
        let map = self.inner.read().await;
        map.get(session_id)
            .map(|channel| channel.agent_activity.clone())
            .unwrap_or_default()
    }

    /// Ranks every synced file in the session by relevance to `query_terms`
    /// (symbol names, typically — either the watcher's `matched_symbols` or
    /// terms pulled from the planning conversation) and greedily returns
    /// files in that order until `budget_chars` of content is collected.
    /// This replaces a fixed file-count cap: the number of files returned
    /// varies with how many are actually relevant and how big they are, not
    /// a flat N regardless of session size or content.
    ///
    /// Scoring: a query term matching one of a file's indexed symbol names
    /// (from `symbols.rs`) counts for more than the same term merely
    /// appearing somewhere in the raw text, since a symbol-name match means
    /// the file *defines or directly names* the thing in question rather
    /// than just mentioning it in passing (e.g. a comment). Files with no
    /// symbol index (unsupported language, or simply unparsed yet) still
    /// get scored via the raw-text fallback, so they're never silently
    /// excluded — just ranked on weaker evidence. Recency (position in
    /// `file_order`) breaks ties among equally-scored files.
    pub async fn relevant_files(
        &self,
        session_id: &str,
        query_terms: &[String],
        exclude_path: Option<&str>,
        budget_chars: usize,
    ) -> Vec<(String, String)> {
        const SYMBOL_MATCH_SCORE: u32 = 3;
        const TEXT_MATCH_SCORE: u32 = 1;

        let map = self.inner.read().await;
        let Some(channel) = map.get(session_id) else {
            return Vec::new();
        };

        // Every synced file is scored, including a zero score for one that
        // matches nothing — this is deliberate, not an oversight: it means
        // empty/unmatched `query_terms` degrade gracefully to a pure
        // recency ordering (via the tiebreak below) instead of returning
        // nothing, so a caller never has to special-case "no terms yet."
        let mut scored: Vec<(u32, usize, &String)> = channel
            .file_order
            .iter()
            .enumerate()
            .filter(|(_, path)| Some(path.as_str()) != exclude_path)
            .filter_map(|(recency_rank, path)| {
                let content = channel.files.get(path)?;
                let symbol_names = channel.symbols.get(path);
                let mut score = 0u32;
                for term in query_terms {
                    let symbol_hit = symbol_names
                        .map(|names| names.iter().any(|symbol| symbol.name == *term))
                        .unwrap_or(false);
                    if symbol_hit {
                        score += SYMBOL_MATCH_SCORE;
                    } else if content.contains(term.as_str()) {
                        score += TEXT_MATCH_SCORE;
                    }
                }
                Some((score, recency_rank, path))
            })
            .collect();

        // Higher score first; among equal scores, more-recently-saved first
        // (lower recency_rank, since file_order is most-recent-first).
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

        let mut selected = Vec::new();
        let mut used_chars = 0usize;
        for (_, _, path) in scored {
            let Some(content) = channel.files.get(path) else {
                continue;
            };
            if used_chars > 0 && used_chars + content.chars().count() > budget_chars {
                break;
            }
            used_chars += content.chars().count();
            selected.push((path.clone(), content.clone()));
        }
        selected
    }
}

#[derive(Debug, Deserialize)]
pub struct WsQuery {
    pub session_id: String,
    // Only for clients from before the Authorization header; a URL ends up in
    // proxy and server logs.
    #[serde(default)]
    pub token: Option<String>,
    // What the client can handle, comma-separated: "file_patch" means it
    // applies patches instead of needing every file whole.
    #[serde(default)]
    pub features: Option<String>,
    // The git branch the client's project is on, so its first catch-up
    // already comes from the right lane.
    #[serde(default)]
    pub branch: Option<String>,
}

/// What this server can handle, sent in the snapshot so clients know.
const SERVER_FEATURES: &[&str] = &["file_patch", "branches", "context_safeguards", "catch_up", "zstd_frames", "claim_requests", "file_delete", "end_session", "file_blob", "file_blob_parts"];

/// What someone's git branch holds that main doesn't, as their own computer
/// reads it from git: no GitHub involved. File names by how far along they
/// are, and the newest commits' first lines. Track draws it on their line.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct BranchWork {
    /// In a commit on the branch.
    #[serde(default)]
    pub committed: Vec<String>,
    /// Staged for the next commit.
    #[serde(default)]
    pub staged: Vec<String>,
    /// Changed, not staged.
    #[serde(default)]
    pub changed: Vec<String>,
    /// The newest commits not in main, newest first.
    #[serde(default)]
    pub log: Vec<String>,
}

impl BranchWork {
    const MAX_FILES: usize = 30;
    const MAX_COMMITS: usize = 8;

    fn is_empty(&self) -> bool {
        self.committed.is_empty() && self.staged.is_empty() && self.changed.is_empty() && self.log.is_empty()
    }

    /// Kept short and plain: secret-looking files are never named, and a
    /// commit's first line goes through the same masking as chat.
    fn cleaned(self) -> Self {
        let paths = |paths: Vec<String>| -> Vec<String> {
            paths
                .into_iter()
                .filter(|path| {
                    !path.is_empty()
                        && path.len() <= 300
                        && !path.chars().any(char::is_control)
                        && !crate::guard::is_sensitive_path(path)
                        && !crate::guard::is_build_leftover(path)
                })
                .take(Self::MAX_FILES)
                .collect()
        };
        Self {
            committed: paths(self.committed),
            staged: paths(self.staged),
            changed: paths(self.changed),
            log: self
                .log
                .into_iter()
                .map(|line| crate::guard::clean_chat(line.lines().next().unwrap_or_default()).chars().take(120).collect::<String>())
                .filter(|line| !line.trim().is_empty())
                .take(Self::MAX_COMMITS)
                .collect(),
        }
    }
}

/// The lane a connection on `branch` syncs in, given the session's main
/// branch.
fn lane_for(main_branch: Option<&str>, branch: &str) -> Lane {
    if branch.is_empty() || main_branch.is_none_or(|main| main == branch) {
        Lane::Main
    } else {
        Lane::Branch(branch.to_string())
    }
}

/// The purpose a shared document or picture is sealed under.
const BLOB_TEXT: &str = "blob";

/// File endings that travel whole: documents and pictures.
const BLOB_ENDINGS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "pages", "numbers", "png", "jpg", "jpeg", "gif",
    "webp", "bmp", "ico", "tif", "tiff", "heic",
];

/// The largest document or picture the team shares, as base64 text: 25 MB of file.
const MAX_BLOB_CHARS: usize = 25 * 1024 * 1024 * 4 / 3 + 8;

/// The largest that travels as one message: 4 MB of file. Anything bigger
/// comes and goes in parts.
const ONE_MESSAGE_BLOB_CHARS: usize = 4 * 1024 * 1024 * 4 / 3 + 8;

/// How much of a document or picture one part carries, as base64 text.
const BLOB_PART_CHARS: usize = 2 * 1024 * 1024;

/// The most parts one file may come in.
const MAX_BLOB_PARTS: usize = MAX_BLOB_CHARS / (64 * 1024) + 1;

/// How many MB of file that much base64 text is, for saying a limit.
fn megabytes(chars: usize) -> usize {
    chars * 3 / 4 / (1024 * 1024)
}

fn is_base64(data: &str) -> bool {
    data.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

/// Why a file at this path isn't shared whatever it holds: a path outside
/// the project, a kind of file that holds keys, or a kind that isn't a
/// document or a picture.
fn blob_path_refusal(path: &str) -> Option<String> {
    if !crate::guard::is_safe_relative_path(path) {
        return Some(format!("Not shared: {path} isn't a path inside the project."));
    }
    if crate::guard::is_sensitive_path(path) {
        return Some(format!("Not shared: {path} is a file that usually holds keys or passwords."));
    }
    let ending = path.rsplit('/').next().and_then(|name| name.rsplit_once('.')).map(|(_, ending)| ending.to_ascii_lowercase());
    if !ending.is_some_and(|ending| BLOB_ENDINGS.contains(&ending.as_str())) {
        return Some(format!("Not shared: {path} isn't a document or a picture."));
    }
    None
}

/// Why a document or picture isn't shared, if it isn't: its path (see
/// `blob_path_refusal`), something over `max_chars`, or data that isn't base64.
fn blob_refusal(path: &str, data: &str, max_chars: usize) -> Option<String> {
    if let Some(reason) = blob_path_refusal(path) {
        return Some(reason);
    }
    if data.len() > max_chars {
        return Some(format!("Not shared: {path} is larger than {} MB.", megabytes(max_chars)));
    }
    if data.is_empty() || !is_base64(data) {
        return Some(format!("Not shared: {path} didn't arrive whole."));
    }
    None
}

/// A document or picture as the messages that carry it to someone: one
/// when it fits, otherwise its parts in order.
fn blob_messages(path: &str, data: &str, hash: &str, size: i64, user_id: &str) -> Vec<serde_json::Value> {
    if data.len() <= ONE_MESSAGE_BLOB_CHARS {
        return vec![json!({"type": "file_blob", "path": path, "data": data, "hash": hash, "size": size, "user_id": user_id})];
    }
    // Base64 is plain ASCII, so any cut is a whole character.
    let parts: Vec<&str> =
        data.as_bytes().chunks(BLOB_PART_CHARS).map(|part| std::str::from_utf8(part).unwrap_or_default()).collect();
    let total = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(index, part)| {
            json!({
                "type": "file_blob_part", "path": path, "hash": hash, "size": size, "user_id": user_id,
                "index": index, "total": total, "data": part,
            })
        })
        .collect()
}

/// Stores a document or picture for the session and passes it to the
/// others in its lane. The reply tells the sender it was taken, or why not.
async fn share_blob(
    state: &AppState,
    session_id: &str,
    user_id: &str,
    connection_id: u64,
    path: String,
    data: String,
    max_chars: usize,
) -> Option<serde_json::Value> {
    if let Some(reason) = blob_refusal(&path, &data, max_chars) {
        return Some(crate::guard::notice(&reason));
    }
    let lane = state.hub.lane(session_id, connection_id).await;
    let hash = crate::patch::content_hash(&data);
    let accepted = json!({"type": "file_blob_accepted", "path": path, "hash": hash});
    // (A picture inside an installed package: taken and dropped, as above.)
    if crate::guard::is_build_leftover(&path) {
        return Some(accepted);
    }
    let known: Option<String> = sqlx::query_scalar("SELECT hash FROM session_blobs WHERE session_id = ? AND lane = ? AND path = ?")
        .bind(session_id)
        .bind(lane.history_key())
        .bind(&path)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
    // The team already has exactly this: nothing to store, nobody to tell.
    if known.as_deref() == Some(hash.as_str()) {
        return Some(accepted);
    }
    let size = data.len() as i64 * 3 / 4;
    let stored = async {
        let mut conn = state.pool.acquire().await?;
        let sealed = crate::store::seal_text(&mut conn, session_id, BLOB_TEXT, &data).await?;
        sqlx::query(
            "INSERT INTO session_blobs (session_id, lane, path, content, hash, size, user_id) VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(session_id, lane, path) DO UPDATE SET content = excluded.content, hash = excluded.hash, \
             size = excluded.size, user_id = excluded.user_id, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        )
        .bind(session_id)
        .bind(lane.history_key())
        .bind(&path)
        .bind(sealed)
        .bind(&hash)
        .bind(size)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
        Ok::<_, sqlx::Error>(())
    }
    .await;
    if let Err(error) = stored {
        eprintln!("ws: storing {path} for session {session_id} failed: {error}");
        return Some(crate::guard::notice(&format!("Not shared: {path} couldn't be stored. Try again.")));
    }
    for message in blob_messages(&path, &data, &hash, size, user_id) {
        state.hub.broadcast_in_lane_except(session_id, &lane, Some(connection_id), &message).await;
    }
    Some(accepted)
}

/// What someone is told when they try to reach a session its owner ended.
pub const SESSION_ENDED: &str = "This session has ended.";

/// Whether the session's owner ended it for everyone.
pub async fn session_has_ended(pool: &sqlx::SqlitePool, session_id: &str) -> bool {
    sqlx::query_scalar::<_, Option<String>>("SELECT ended_at FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten()
        .is_some()
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(params): Query<WsQuery>,
    headers: axum::http::HeaderMap,
    State(state): State<AppState>,
) -> Result<Response, AppError> {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_string)
        .or(params.token.clone())
        .ok_or_else(|| AppError::Unauthorized("missing token".into()))?;
    let claims = decode_jwt(&token, &state.jwt_secret)?;
    // A phone's pass is good for one session, and only to look in on it,
    // whatever the connection asks for.
    let phone_pass = claims.scope.is_some();
    if phone_pass && crate::auth::phone_session(&claims) != Some(params.session_id.as_str()) {
        return Err(AppError::Unauthorized("this pass is for another session".into()));
    }
    let user_id = claims.sub;

    let membership: Option<(String,)> =
        sqlx::query_as("SELECT user_id FROM session_members WHERE session_id = ? AND user_id = ?")
            .bind(&params.session_id)
            .bind(&user_id)
            .fetch_optional(&state.pool)
            .await?;

    if membership.is_none() {
        return Err(AppError::Unauthorized(
            "not a member of this session".into(),
        ));
    }
    if session_has_ended(&state.pool, &params.session_id).await {
        return Err(AppError::BadRequest(SESSION_ENDED.into()));
    }

    let session_id = params.session_id;
    let patches = params
        .features
        .as_deref()
        .is_some_and(|features| features.split(',').any(|feature| feature.trim() == "file_patch"));
    // The client reads (and may send) zstd-compressed binary frames.
    let compressed = params
        .features
        .as_deref()
        .is_some_and(|features| features.split(',').any(|feature| feature.trim() == "zstd_frames"));
    // A phone looking in asks for "watch"; with a phone's pass it is one
    // whether it asks or not.
    let watching = phone_pass
        || params
            .features
            .as_deref()
            .is_some_and(|features| features.split(',').any(|feature| feature.trim() == "watch"));
    Ok(ws
        .max_message_size(crate::guard::MAX_WS_MESSAGE_BYTES)
        .max_frame_size(crate::guard::MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, session_id, user_id, patches, compressed, params.branch, watching)))
}

/// A readable name for every member of the session, keyed by user id. Users
/// only have an email on record, so the part before the "@" stands in.
pub(crate) async fn member_display_names(state: &AppState, session_id: &str) -> HashMap<String, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT users.id, users.email FROM session_members \
         JOIN users ON users.id = session_members.user_id \
         WHERE session_members.session_id = ?",
    )
    .bind(session_id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_else(|error| {
        eprintln!("ws: loading member names for {session_id} failed: {error}");
        Vec::new()
    });
    rows.into_iter()
        .map(|(id, email)| {
            let name = email.split('@').next().unwrap_or(&email).to_string();
            (id, name)
        })
        .collect()
}

/// How long an app has to answer the server's ping before it's dropped. A
/// laptop that is busy, or that macOS has slowed while the app is in the
/// background, can take several seconds; dropping it then would force a
/// reconnect in the middle of someone's work.
const PONG_DEADLINE: Duration = Duration::from_secs(30);

async fn handle_socket(
    mut socket: WebSocket,
    state: AppState,
    session_id: String,
    user_id: String,
    patches: bool,
    compressed: bool,
    branch: Option<String>,
    watching: bool,
) {
    let mut connection = if watching {
        state.hub.add_watcher(&session_id, &user_id).await
    } else {
        state.hub.add_peer(&session_id, &user_id).await
    };
    // The stay is noted for the owner's numbers; a phone looking in isn't one.
    let stay = if watching { None } else { crate::usage::arrived(&state.pool, &session_id, &user_id).await };
    // One place per person: joining from another window or computer moves
    // the session there, so nobody shows up twice (or as two leaders). A
    // phone looking in isn't such a place.
    if user_id != AGENT_USER_ID && !watching {
        state.hub.move_out_others(&session_id, &user_id, connection.id).await;
    }
    if patches {
        state.hub.set_patches(&session_id, connection.id, true).await;
    }
    if let Some(branch) = branch.as_deref() {
        let (_, main_branch) = state.hub.set_branch(&session_id, connection.id, branch, None).await;
        // Everyone already here learns which branch the newcomer is on.
        state
            .hub
            .broadcast(
                &session_id,
                &json!({"type": "branch_info", "user_id": user_id, "branch": clean_branch(branch), "main_branch": main_branch}),
            )
            .await;
    }
    // A channel with no files yet might be brand new, or might be an empty
    // shell the server just recreated after a restart: its files come back
    // from what was stored before anyone reads from it. A no-op when the
    // channel already has files, which is the common case on every join
    // after the first.
    rehydrate_session(&state, &session_id).await;

    let contracts: Vec<Contract> = sqlx::query_as("SELECT * FROM contracts WHERE session_id = ?")
        .bind(&session_id)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let intents: Vec<Intent> = sqlx::query_as("SELECT * FROM intents WHERE session_id = ?")
        .bind(&session_id)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let peers = state.hub.peer_ids(&session_id).await;
    let branch_map = state.hub.branches(&session_id).await;
    let blueprint = state.hub.get_blueprint(&session_id).await;
    // Phase 7 resume: a reconnecting client needs its files/chat history
    // back, not just contracts/intents/blueprint — those three were already
    // covered, but files and chat were previously dropped on reconnect.
    let (chat_history, has_more_history) = match load_chat_page(&state, &session_id, "", None, SNAPSHOT_CHAT_LIMIT).await {
        Ok(page) => page,
        Err(error) => {
            eprintln!("ws: loading chat history for {session_id} failed: {error}");
            (state.hub.recent_chat_history(&session_id, CHAT_HISTORY_CAP).await, false)
        }
    };
    let window_start = chat_history.len().saturating_sub(CHAT_HISTORY_CAP);
    state
        .hub
        .seed_history_if_empty(&session_id, chat_history[window_start..].to_vec())
        .await;
    team::rehydrate(&state, &session_id).await;
    let (digest, digest_through_id) = state.hub.get_digest(&session_id).await;
    let tasks = state.hub.get_tasks(&session_id).await;
    let changes = state.hub.get_changes(&session_id).await;
    let agent_activity = state.hub.get_agent_activity(&session_id).await;
    let track = state.hub.get_track(&session_id).await;
    let track_commits = state.hub.get_track_commits(&session_id).await;
    let track_work = state.hub.get_track_work(&session_id).await;
    state
        .hub
        .seed_agent_steps_if_empty(&session_id, remembered_agent_steps(&state.pool, &session_id).await)
        .await;
    let agent_steps = state.hub.recent_agent_steps(&session_id).await;
    state
        .hub
        .seed_agent_runs_if_empty(&session_id, remembered_agent_runs(&state.pool, &session_id).await)
        .await;
    let agent_runs = state.hub.recent_agent_runs(&session_id).await;
    let decisions = crate::memory::decisions(&state.pool, &session_id).await;
    let context_flags = crate::memory::flags(&state.pool, &session_id).await;
    let claims = state.hub.get_claims(&session_id).await;
    let presence = state.hub.get_presence(&session_id).await;
    let metrics = state.hub.get_metrics(&session_id).await;
    // (has_leader, owner_id, name) — every peer needs this from the
    // session's own record, not just whoever created it locally, so
    // everyone agrees on whether this session has a leader, who it is,
    // and what the session is actually called (a joiner otherwise has no
    // way to learn the name the creator typed — see problem.md #8).
    let leader_info: Option<(bool, String, String, String)> =
        sqlx::query_as("SELECT has_leader, owner_id, name, goal FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    let session_owner = leader_info.as_ref().map(|(_, owner_id, _, _)| owner_id.clone());
    let (has_leader, leader_id, session_name, session_goal) = match leader_info {
        Some((has_leader, owner_id, name, goal)) => {
            (has_leader, has_leader.then_some(owner_id), name, goal)
        }
        None => (true, None, String::new(), String::new()),
    };

    let peer_names = member_display_names(&state, &session_id).await;
    // Who said what while this person was away, by name ("Alice", "Alice's AI").
    let catch_up = state.hub.catch_up_digest(&session_id, &user_id).await.map(|digest| {
        // "alice" reads as a name when it looks like one: "Alice".
        let name = |id: &str| {
            let name = peer_names.get(id).cloned().unwrap_or_else(|| id.to_string());
            let mut chars = name.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => name,
            }
        };
        name_catch_up_lines(&digest, &name)
    });
    let github_repo: Option<String> = sqlx::query_scalar("SELECT github_repo FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None)
        .flatten();

    let agent_listens = crate::listen::is_on(&state.pool, &session_id).await;
    let invite_token: Option<String> = sqlx::query_scalar("SELECT invite_token FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None)
        .flatten();

    let join_requests = if owner_id_for_requests(&state, &session_id).await.as_deref() == Some(user_id.as_str()) {
        crate::handlers::pending_join_requests(&state.pool, &session_id).await
    } else {
        Vec::new()
    };
    let snapshot = json!({
        "join_requests": join_requests,
        "github_repo": github_repo,
        "agent_listens": agent_listens,
        "invite_token": invite_token,
        "chats": crate::chats::list(&state, &session_id).await,
        "closed_chats": crate::chats::closed(&state, &session_id).await,
        "join_code": crate::handlers::ensure_join_code(&state.pool, &session_id).await,
        "type": "snapshot",
        // What every server does, and what this one is set up for.
        "features": SERVER_FEATURES.iter().copied().chain(state.github.is_some().then_some("github_app")).collect::<Vec<_>>(),
        "main_branch": branch_map.0,
        "branches": branch_map.1.iter().map(|(user_id, branch)| json!({"user_id": user_id, "branch": branch})).collect::<Vec<_>>(),
        "contracts": contracts,
        "intents": intents,
        "peers": peers,
        "blueprint": blueprint,
        // File contents aren't sent: they can be the whole codebase, and
        // clients get each file's shared text when they open it.
        "chat_history": chat_history,
        "has_more_history": has_more_history,
        "digest": digest,
        "digest_through_id": digest_through_id,
        "tasks": tasks,
        "changes": changes,
        "agent_activity": agent_activity,
        "track": track,
        "track_commits": track_commits,
        "track_work": track_work,
        "agent_steps": agent_steps,
        "agent_runs": agent_runs,
        "decisions": decisions,
        "context_flags": context_flags,
        "claims": claims,
        "catch_up": catch_up,
        "presence": presence,
        "metrics": metrics,
        "has_leader": has_leader,
        "leader_id": leader_id,
        "owner_id": session_owner,
        "name": session_name,
        "goal": session_goal,
        "peer_names": peer_names,
        "previews": state
            .previews
            .in_session(&session_id)
            .into_iter()
            .map(|(user_id, port, token)| json!({"user_id": user_id, "port": port, "token": token}))
            .collect::<Vec<_>>(),
    });

    if socket
        .send(crate::catchup::frame(snapshot.to_string(), compressed))
        .await
        .is_err()
    {
        state.hub.unsubscribe(&session_id, connection.id).await;
        crate::usage::left(&state.pool, stay).await;
        if !watching {
            state.hub.remove_peer(&session_id, &user_id).await;
        }
        return;
    }

    // Looking in from a phone isn't joining: nobody is told.
    if !watching {
        state
            .hub
            .broadcast(
                &session_id,
                &json!({
                    "type": "peer_joined",
                    "user_id": user_id,
                    "name": peer_names.get(&user_id),
                }),
            )
            .await;
    }

    let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
    ping_interval.tick().await; // first tick fires immediately; consume it so we don't ping right on connect

    let mut awaiting_pong = false;
    let mut pong_deadline = Box::pin(tokio::time::sleep(Duration::from_secs(3600)));

    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                if awaiting_pong {
                    break;
                }
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                awaiting_pong = true;
                pong_deadline = Box::pin(tokio::time::sleep(PONG_DEADLINE));
            }
            _ = &mut pong_deadline, if awaiting_pong => {
                break;
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Pong(_))) => { awaiting_pong = false; }
                    Some(Ok(Message::Text(text))) => {
                        if let Some(reply) = handle_client_message(&state, &session_id, &user_id, connection.id, text.as_str()).await
                            && socket.send(crate::catchup::frame(reply.to_string(), compressed)).await.is_err() {
                                break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) if compressed => {
                        let Some(text) = crate::catchup::unframe(&bytes) else {
                            break;
                        };
                        if let Some(reply) = handle_client_message(&state, &session_id, &user_id, connection.id, &text).await
                            && socket.send(crate::catchup::frame(reply.to_string(), compressed)).await.is_err() {
                                break;
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        // tungstenite already queued the close-reply frame; keep draining
                        // briefly so it actually flushes before we drop the socket, instead
                        // of the peer seeing an abrupt TCP close.
                        let _ = tokio::time::timeout(Duration::from_secs(2), async {
                            while socket.recv().await.is_some() {}
                        })
                        .await;
                        break;
                    }
                    None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
            outgoing = connection.rx.recv() => {
                match outgoing {
                    Some(msg) => {
                        connection.pending.fetch_sub(1, Ordering::Relaxed);
                        let msg = match msg {
                            Message::Text(text) if compressed && text.len() > crate::catchup::COMPRESS_OVER => {
                                crate::catchup::frame(text.to_string(), true)
                            }
                            other => other,
                        };
                        if socket.send(msg).await.is_err() {
                            break;
                        }
                    }
                    // Dropped by `broadcast` as stalled; the client resyncs
                    // when it reconnects.
                    None => break,
                }
            }
        }
    }

    state.hub.unsubscribe(&session_id, connection.id).await;
    crate::usage::left(&state.pool, stay).await;
    if watching {
        // It was never counted as the person being here.
        return;
    }
    if !state.hub.remove_peer(&session_id, &user_id).await {
        // Still connected elsewhere (another window or device): not gone.
        return;
    }
    // Their app is no longer reachable once they're gone.
    stop_preview(&state, &session_id, &user_id).await;
    state
        .hub
        .broadcast(
            &session_id,
            &json!({"type": "peer_left", "user_id": user_id}),
        )
        .await;
    // Their agents stopped with them, so their files are free again.
    let claims = state.hub.get_claims(&session_id).await;
    state
        .hub
        .broadcast(&session_id, &json!({"type": "claims", "claims": claims}))
        .await;
}

async fn stop_preview(state: &AppState, session_id: &str, user_id: &str) {
    if state.previews.stop(session_id, user_id) {
        state
            .hub
            .broadcast(
                session_id,
                &json!({"type": "preview", "user_id": user_id, "port": null, "token": null}),
            )
            .await;
    }
}

/// Stores the session's change list so it outlives a server restart.
async fn persist_changes(state: &AppState, session_id: &str) {
    let changes = state.hub.get_changes(session_id).await;
    let encoded = match serde_json::to_string(&changes) {
        Ok(encoded) => encoded,
        Err(error) => {
            eprintln!("ws: encoding changes for {session_id} failed: {error}");
            return;
        }
    };
    if let Err(error) = sqlx::query(
        "INSERT INTO session_changes (session_id, changes) VALUES (?, ?) \
         ON CONFLICT(session_id) DO UPDATE SET changes = excluded.changes, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    )
    .bind(session_id)
    .bind(encoded)
    .execute(&state.pool)
    .await
    {
        eprintln!("ws: saving changes for {session_id} failed: {error}");
    }
}

/// Most a catch-up reply carries, so one join can't flood a client.
const CATCH_UP_MAX_BYTES: usize = 8 * 1024 * 1024;

/// The session's files for someone catching up, by path, up to
/// `CATCH_UP_MAX_BYTES`; the flag says whether any were left out.
fn files_for_catch_up(files: HashMap<String, String>) -> (Vec<serde_json::Value>, bool) {
    let mut files: Vec<(String, String)> = files.into_iter().collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut total = 0;
    let mut included = Vec::new();
    let mut truncated = false;
    for (path, content) in files {
        if total + content.len() > CATCH_UP_MAX_BYTES {
            truncated = true;
            continue;
        }
        total += content.len();
        included.push(json!({"path": path, "content": content}));
    }
    (included, truncated)
}

/// The most files one catch-up request may ask for.
const MAX_FETCH_FILES: usize = 500;

#[derive(Debug, Deserialize)]
struct CatchUpWant {
    path: String,
    // The client's chunks of its copy, in order, by `catchup::chunk_name`.
    #[serde(default)]
    have: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Chat {
        text: String,
        // The sender's own AI is handling an "@agent" mention (it can reach
        // their files and run commands; the server's agent can't), so the
        // server shouldn't also answer it.
        #[serde(default)]
        local_agent: bool,
        // Which chat of the session it's said in; none for the first one.
        #[serde(default)]
        chat_id: Option<String>,
    },
    // Chats inside the session (see `chats`): start one, name it, close it.
    ChatNew { id: String, #[serde(default)] title: String },
    ChatRename { id: String, title: String },
    ChatClose { id: String },
    ChatReopen { id: String },
    // After a reconnect: what was said in one chat since `after_id`.
    ChatSince {
        #[serde(default)]
        chat_id: Option<String>,
        after_id: i64,
    },
    // Someone joining (or rejoining) catches up on the files the team
    // synced while they weren't connected.
    FilesRequest,
    // A document or picture, whole: a file that isn't text travels as it
    // is, as base64. Only the newest version is kept.
    FileBlob {
        path: String,
        data: String,
    },
    // One part of a document or picture too big for one message: parts of
    // `total`, in order from 0, of the file whose version is `hash`.
    FileBlobPart {
        path: String,
        hash: String,
        index: usize,
        total: usize,
        data: String,
    },
    // Which documents and pictures the team has, by path and version.
    BlobsRequest,
    // One of them, whole.
    BlobGet {
        path: String,
    },
    // The same, sending only what differs: `root` fingerprints the files the
    // client already knows (see `catchup`).
    CatchUpRequest {
        #[serde(default)]
        root: Option<String>,
    },
    // The files that differ, each with the chunks the client already has.
    CatchUpFetch {
        files: Vec<CatchUpWant>,
    },
    // A model reply generated on one client (with that user's own key),
    // relayed so the whole session sees one conversation.
    AiReply { label: String, text: String, #[serde(default)] chat_id: Option<String> },
    // Clients still send a `sender` field; it's ignored (unknown fields are
    // skipped) because the server stamps the authenticated user instead.
    FileOpen { path: String },
    // `origin` says why the file is being sent: "share" (the Share button,
    // not a change), "agent" (an AI agent wrote it), or a human edit.
    FileSave {
        path: String,
        content: String,
        #[serde(default)]
        origin: Option<String>,
        // The version the sender's change starts from. When given and the
        // team's copy has moved on, the save is refused (`file_resend`) so
        // the sender merges first instead of overwriting a teammate's work.
        #[serde(default)]
        base_hash: Option<String>,
    },
    // A file removed for the team. Only the exact version the sender last
    // had is removed, so a teammate's newer change is never thrown away.
    FileDelete {
        path: String,
        base_hash: String,
    },
    // A saved file sent as the lines that changed since `base_hash`, the
    // version the sender last knew the team had. The server applies it only
    // to that exact version and otherwise asks for the whole file.
    FilePatch {
        path: String,
        base_hash: String,
        hash: String,
        patch: Vec<crate::patch::PatchOp>,
        #[serde(default)]
        origin: Option<String>,
    },
    // The git branch this connection's project is on now ("" for none).
    // Files then sync with others on that branch only.
    SetBranch {
        branch: String,
        #[serde(default)]
        share_across: Option<bool>,
    },
    // A client couldn't apply a patch (its copy wasn't the base) and wants
    // the whole file. `sender` and `origin` describe the change it missed.
    FileFetch {
        path: String,
        #[serde(default)]
        sender: Option<String>,
        #[serde(default)]
        origin: Option<String>,
    },
    // A live cursor/caret position within `path`, broadcast on a best-effort
    // basis as the sender's editor selection moves. Not persisted anywhere
    // (no `Hub` state, not part of `Snapshot`) — purely ephemeral, relayed
    // straight through the same way `FileOpen` is, since a newly-joining
    // peer doesn't need anyone's historical cursor position, only live
    // updates from the moment they connect onward.
    CursorMoved { path: String, row: u32 },
    // Requests (or re-requests, after a reconnect) a CRDT replica id and the
    // current text for `path`, so the client can construct a local buffer
    // that merges correctly with everyone else's edits from this point on.
    BufferJoin { path: String },
    // A locally-generated edit operation, produced by the client's own
    // buffer, to merge into the server's mirror and relay to every other peer.
    BufferOp {
        path: String,
        op: WireOperation,
        #[serde(default)]
        origin: Option<String>,
    },
    // Asks for up to `limit` messages older than `before_id`.
    ChatHistory {
        before_id: i64,
        #[serde(default)]
        limit: Option<i64>,
        #[serde(default)]
        chat_id: Option<String>,
    },
    // Turns the discussion so far into a task board with an owner per task.
    AssignTasks,
    TaskUpdate { id: String, status: String },
    TaskAssign { id: String, #[serde(default)] assignee: Option<String> },
    // The files this user's agents hold right now, replacing the last set.
    SetClaims { claims: Vec<FileClaim> },
    // An agent asks for one piece of code before writing it; answered with
    // `claim_reply` (same `request_id`) right away.
    ClaimRequest { request_id: u64, claim: FileClaim },
    // Owner only: whether the team agent follows the chat and speaks up on
    // its own (see listen.rs).
    SetAgentListens { on: bool },
    // Owner only: ends the session for everyone. Nobody can connect to it
    // or join it again; each person keeps the files on their computer.
    EndSession,
    // Share (or stop sharing) the app this user runs on localhost:<port>.
    PreviewStart { port: u16 },
    PreviewStop,
    // The sharer changed a file: open preview pages reload.
    PreviewChanged,
    // This user's IDE answering a `preview_request` it was sent.
    PreviewResponse {
        id: u64,
        #[serde(flatten)]
        reply: crate::preview::Reply,
    },
    // This user's agent backed off because `holder` (a teammate's agent) is
    // already changing the same definitions in `path`.
    AgentCollision {
        path: String,
        #[serde(default)]
        symbols: Vec<String>,
        holder: String,
    },
    // How this person's copy compares with main, for Track: how many files
    // aren't in main yet and how many in main they haven't taken. Counts
    // only; names come in `work`, and only from someone who shows their
    // changes to the team.
    Track {
        #[serde(default)]
        ahead: u32,
        #[serde(default)]
        behind: u32,
        // On a git branch of their own: commits ahead of main, and behind.
        #[serde(default)]
        commits: Option<[u32; 2]>,
        #[serde(default)]
        work: Option<BranchWork>,
    },
    // What this user's AI agent is doing, so everyone (and every other
    // agent) knows who is working on what. `None` status clears it.
    AgentActivity {
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        detail: Option<String>,
        #[serde(default)]
        task_id: Option<String>,
    },
    // One step of an agent's work, at the level its user chose to share.
    // `remember` keeps it for team memory; otherwise it's only shown live.
    AgentStep {
        agent: String,
        kind: String,
        text: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        remember: bool,
        // The run this step belongs to, if any.
        #[serde(default)]
        run_id: Option<String>,
    },
    // An agent run started or changed: its goal, status, files and summary.
    AgentRun {
        run_id: String,
        agent: String,
        goal: String,
        status: String,
        #[serde(default)]
        files: Vec<String>,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        remember: bool,
        #[serde(default)]
        tokens: Option<u64>,
    },
    // From a person's phone to their own computer: a task for their AI
    // there, in Ask, Plan or Cloud. Never a mode that runs commands on the
    // computer with nobody at it.
    RemoteAsk {
        text: String,
        mode: String,
    },
    // From a computer, about a task it was handed from outside: "started",
    // "refused", "done" or "failed", with the AI's answer and what it changed.
    RemoteAskUpdate {
        ask_id: String,
        state: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        files: Vec<String>,
        // For "needs_ok": the name of the step that waits for a yes.
        #[serde(default)]
        id: Option<String>,
        // For "pr": the page where the pull request is opened.
        #[serde(default)]
        link: Option<String>,
    },
    // From a phone: yes or no to a step its person's AI is waiting on.
    RemoteOk {
        id: String,
        allow: bool,
    },
    // From a phone: send the last task's files as a pull request.
    RemotePr,
    // A teammate's verdict on a finished run.
    AgentRunReview {
        user_id: String,
        run_id: String,
        verdict: String,
        #[serde(default)]
        note: Option<String>,
    },
    // Pin a line from the chat as a team decision; every agent gets these.
    // With `check`, a decision that may change pinned ones isn't pinned yet:
    // the sender gets `decision_check` and chooses to replace or keep both.
    // With `replaces`, the new decision takes that one's place.
    PinDecision {
        text: String,
        #[serde(default)]
        replaces: Option<i64>,
        #[serde(default)]
        check: bool,
    },
    UnpinDecision { id: i64 },
    // "This is wrong": withholds an agent run, an agent step or the
    // discussion summary from every agent until it's unflagged.
    FlagContext {
        key: String,
        #[serde(default)]
        note: Option<String>,
    },
    UnflagContext { key: String },
    // "I received this file": whether it is now in the sender's copy or
    // waiting for their review. Lets everyone see who has which version.
    FileAck { path: String, applied: bool },
    // Two people changed the same lines of a file, found by the one holding
    // both versions; everyone is told. `resolved` clears it again.
    FileConflict {
        path: String,
        #[serde(default)]
        with: Option<String>,
        #[serde(default)]
        resolved: bool,
    },
    // What a saved-but-unsent file defines (signatures only, never its
    // body), so teammates' AIs can build against it without waiting.
    FilePreview {
        path: String,
        #[serde(default)]
        outline: Vec<String>,
    },
    // This user's agent is about to change functions others may call: the
    // old and new signatures, sent before the file itself is synced.
    AgentIntent {
        path: String,
        #[serde(default)]
        agent: String,
        #[serde(default)]
        changes: Vec<IntentChange>,
    },
    // "Hold on": asks `to`'s agent to stop changing `names` in `path`.
    IntentHold {
        to: String,
        path: String,
        #[serde(default)]
        names: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
struct IntentChange {
    name: String,
    old: String,
    #[serde(default)]
    new: Option<String>,
}

const MAX_INTENT_CHANGES: usize = 12;

const AGENT_RUN_STATUSES: &[&str] = &["running", "done", "failed", "stopped"];
// "withdrawn" takes back the reviewer's own earlier review: a second click
// on the thumb they already chose.
/// What sealed chat messages and saved AI steps are bound to (see
/// `store::seal_text`).
pub const CHAT_TEXT: &str = "chat";
pub const STEP_TEXT: &str = "step";
pub const DIGEST_TEXT: &str = "digest";
pub const DECISION_TEXT: &str = "decision";

const AGENT_RUN_VERDICTS: &[&str] = &["accepted", "changes", "withdrawn"];
const VERDICT_WITHDRAWN: &str = "withdrawn";
const RECENT_AGENT_RUNS: usize = 30;
const MAX_RUN_FILES: usize = 50;

/// A run id is short and plain, so it can't smuggle anything into a page or log.
fn clean_run_id(run_id: &str) -> Option<String> {
    let run_id = run_id.trim();
    (!run_id.is_empty()
        && run_id.len() <= 64
        && run_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then(|| run_id.to_string())
}

fn trimmed(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// Checks a run update's fields and trims them to size; `None` drops it.
fn clean_agent_run(
    user_id: &str,
    run_id: &str,
    agent: &str,
    goal: &str,
    status: &str,
    files: &[String],
    summary: Option<&str>,
    remember: bool,
) -> Option<AgentRun> {
    let run_id = clean_run_id(run_id)?;
    if !AGENT_RUN_STATUSES.contains(&status) {
        return None;
    }
    let goal = crate::guard::redact_secrets(&trimmed(goal, 500));
    if goal.is_empty() {
        return None;
    }
    let agent = trimmed(agent, 60);
    let mut seen = HashSet::new();
    let files = files
        .iter()
        .map(|path| trimmed(path, 400))
        .filter(|path| !path.is_empty() && seen.insert(path.clone()))
        .take(MAX_RUN_FILES)
        .collect();
    let now = chrono::Utc::now().to_rfc3339();
    Some(AgentRun {
        user_id: user_id.to_string(),
        run_id,
        agent: if agent.is_empty() { "agent".to_string() } else { agent },
        goal,
        status: status.to_string(),
        files,
        summary: summary
            .map(|summary| crate::guard::redact_secrets(&trimmed(summary, MAX_AGENT_STEP_CHARS)))
            .filter(|summary| !summary.is_empty()),
        reviews: Vec::new(),
        started_at: now.clone(),
        updated_at: now,
        tokens: None,
        remember,
    })
}

async fn remembered_agent_runs(pool: &sqlx::SqlitePool, session_id: &str) -> Vec<AgentRun> {
    let rows: Vec<(String, String, String, String, String, String, Option<String>, String, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT user_id, run_id, agent, goal, status, files, summary, reviews, started_at, updated_at, tokens \
         FROM agent_runs WHERE session_id = ? ORDER BY updated_at DESC LIMIT ?",
    )
    .bind(session_id)
    .bind(RECENT_AGENT_RUNS as i64)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut runs: Vec<AgentRun> = rows
        .into_iter()
        .map(|(user_id, run_id, agent, goal, status, files, summary, reviews, started_at, updated_at, tokens)| AgentRun {
            user_id,
            run_id,
            agent,
            goal,
            status,
            files: serde_json::from_str(&files).unwrap_or_default(),
            summary,
            reviews: serde_json::from_str(&reviews).unwrap_or_default(),
            started_at,
            updated_at,
            tokens: tokens.map(|tokens| tokens as u64),
            remember: true,
        })
        .collect();
    runs.reverse();
    runs
}

/// The latest steps people chose to keep, oldest first, shaped as broadcast.
async fn remembered_agent_steps(pool: &sqlx::SqlitePool, session_id: &str) -> Vec<serde_json::Value> {
    let rows: Vec<(String, String, String, String, Option<String>, Option<String>, String)> = sqlx::query_as(
        "SELECT user_id, agent, kind, text, path, run_id, created_at FROM agent_steps \
         WHERE session_id = ? ORDER BY id DESC LIMIT ?",
    )
    .bind(session_id)
    .bind(RECENT_AGENT_STEPS as i64)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut rows = rows;
    if let Ok(mut conn) = pool.acquire().await
        && let Err(error) = crate::store::open_texts(&mut conn, session_id, STEP_TEXT, rows.iter_mut().map(|row| &mut row.3)).await
    {
        eprintln!("ws: opening saved agent steps for {session_id} failed: {error}");
    }
    rows.into_iter()
        .rev()
        .map(|(user_id, agent, kind, text, path, run_id, at)| {
            json!({
                "type": "agent_step",
                "user_id": user_id,
                "agent": agent,
                "kind": kind,
                "text": text,
                "path": path,
                "run_id": run_id,
                "at": at,
            })
        })
        .collect()
}

async fn save_agent_run(pool: &sqlx::SqlitePool, session_id: &str, run: &AgentRun) {
    if !run.remember {
        return;
    }
    let result = sqlx::query(
        "INSERT INTO agent_runs (session_id, user_id, run_id, agent, goal, status, files, summary, reviews, started_at, updated_at, tokens) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (session_id, user_id, run_id) DO UPDATE SET \
         status = excluded.status, files = excluded.files, summary = excluded.summary, \
         reviews = excluded.reviews, updated_at = excluded.updated_at, tokens = excluded.tokens",
    )
    .bind(session_id)
    .bind(&run.user_id)
    .bind(&run.run_id)
    .bind(&run.agent)
    .bind(&run.goal)
    .bind(&run.status)
    .bind(serde_json::to_string(&run.files).unwrap_or_else(|_| "[]".into()))
    .bind(&run.summary)
    .bind(serde_json::to_string(&run.reviews).unwrap_or_else(|_| "[]".into()))
    .bind(&run.started_at)
    .bind(&run.updated_at)
    .bind(run.tokens.map(|tokens| tokens as i64))
    .execute(pool)
    .await;
    if let Err(error) = result {
        eprintln!("ws: saving an agent run for {session_id} failed: {error}");
    }
}

const AGENT_STEP_KINDS: &[&str] = &["plan", "reasoning", "action", "result"];
const MAX_AGENT_STEP_CHARS: usize = 2_000;
/// The ways a phone may ask its person's computer to work. Agent runs
/// commands there: each one that needs a yes is asked on the phone, and
/// carried out only once the phone says so.
const REMOTE_ASK_MODES: &[&str] = &["ask", "plan", "agent", "cloud"];

const MAX_AGENT_STEPS_PER_SECOND: u32 = 10;
const RECENT_AGENT_STEPS: usize = 100;

/// Checks a shared step's fields and trims them to size; `None` drops it.
fn clean_agent_step(agent: &str, kind: &str, text: &str, path: Option<&str>) -> Option<(String, String, String, Option<String>)> {
    if !AGENT_STEP_KINDS.contains(&kind) || text.trim().is_empty() {
        return None;
    }
    let agent: String = agent.trim().chars().take(60).collect();
    let text: String = text.trim().chars().take(MAX_AGENT_STEP_CHARS).collect();
    let text = crate::guard::redact_secrets(&text);
    let path = path
        .map(|path| path.trim().chars().take(400).collect::<String>())
        .filter(|path| !path.is_empty());
    Some((if agent.is_empty() { "agent".to_string() } else { agent }, kind.to_string(), text, path))
}

/// Parses an inbound text frame and dispatches it. The sender's identity for
/// chat always comes from the authenticated `user_id`, not the payload, so a
/// peer can't post chat messages impersonating someone else. Unknown types
/// and malformed JSON are ignored silently. Returns a reply to send back to
/// just this connection, for message types (like `BufferJoin`) whose
/// response is peer-specific rather than something to broadcast.
async fn handle_client_message(
    state: &AppState,
    session_id: &str,
    user_id: &str,
    connection_id: u64,
    text: &str,
) -> Option<serde_json::Value> {
    let Ok(message) = serde_json::from_str::<ClientMessage>(text) else {
        return None;
    };
    // A watcher (someone's phone) talks and hands tasks to its own
    // computer; nothing else it sends is acted on.
    let watching = state.hub.is_watcher(session_id, connection_id).await;
    if watching && !matches!(message, ClientMessage::Chat { .. } | ClientMessage::RemoteAsk { .. } | ClientMessage::RemoteOk { .. } | ClientMessage::RemotePr) {
        return None;
    }

    match message {
        ClientMessage::RemoteAsk { text, mode } => {
            if !watching {
                return None;
            }
            let text = crate::guard::clean_chat(&text);
            let mode = mode.trim().to_lowercase();
            if text.is_empty() || !REMOTE_ASK_MODES.contains(&mode.as_str()) {
                return Some(json!({"type": "remote_ask_result", "delivered": false, "reason": "Say what to do, in Ask, Plan, Agent or Cloud."}));
            }
            let delivered = state
                .hub
                .send_to_workplaces(session_id, user_id, &json!({"type": "remote_ask", "text": text, "mode": mode, "from": "phone", "ask_id": "phone"}))
                .await;
            let reason = if delivered { "" } else { "Your computer isn't in this session right now. Open I there first." };
            Some(json!({"type": "remote_ask_result", "delivered": delivered, "reason": reason}))
        }
        ClientMessage::RemoteOk { id, allow } => {
            // A phone's yes or no to a step its person's AI wants to take:
            // it goes to that person's own computer and nowhere else.
            if !watching {
                return None;
            }
            let answer = json!({"type": "remote_ok", "id": trimmed(&id, 20), "allow": allow});
            state.hub.send_to_workplaces(session_id, user_id, &answer).await;
            None
        }
        ClientMessage::RemotePr => {
            // A phone asking its person's own computer to send the last
            // task's files as a branch and say where the pull request is
            // opened. The push is made there, with that computer's git:
            // no code and no repository key ever comes through here.
            if !watching {
                return None;
            }
            let delivered = state.hub.send_to_workplaces(session_id, user_id, &json!({"type": "remote_pr"})).await;
            (!delivered).then(|| json!({"type": "remote_ask_update", "state": "pr", "text": "Your computer isn't in this session right now. Open I there and try again."}))
        }
        ClientMessage::RemoteAskUpdate { ask_id, state: said, text, files, id, link } => {
            // A computer saying how a task it was handed is going. That is
            // for the person who asked, where they asked: Slack, Jira, or
            // their own phone. The team never sees it.
            if watching {
                return None;
            }
            let text = text.map(|text| crate::guard::clean_chat(&text)).filter(|text| !text.is_empty());
            // A step waiting for a yes is asked on the person's phone only.
            if said == "needs_ok" {
                let ask = json!({"type": "remote_ask_update", "state": "needs_ok", "id": id.map(|id| trimmed(&id, 20)), "text": text});
                state.hub.send_to_watchers(session_id, user_id, &ask).await;
                return None;
            }
            // How sending a pull request went, with the page to open it on.
            if said == "pr" {
                let link = link.filter(|link| link.starts_with("https://") && link.len() <= 4000 && !link.chars().any(char::is_control));
                let told = json!({"type": "remote_ask_update", "state": "pr", "text": text, "link": link});
                state.hub.send_to_watchers(session_id, user_id, &told).await;
                return None;
            }
            if !crate::outside::ASK_STATES.contains(&said.as_str()) {
                return None;
            }
            let ask_id = trimmed(&ask_id, 40);
            let files: Vec<String> = files.iter().map(|path| trimmed(path, 400)).filter(|path| !path.is_empty()).take(20).collect();
            if !crate::outside::take_update(state, session_id, user_id, &ask_id, &said, text.as_deref(), &files).await {
                let update = json!({"type": "remote_ask_update", "state": said, "text": text, "files": files});
                state.hub.send_to_watchers(session_id, user_id, &update).await;
            }
            None
        }
        ClientMessage::Chat { text, local_agent, chat_id } => {
            let text = crate::guard::clean_chat(&text);
            if !text.is_empty() {
                let chat_id = crate::chats::known(state, session_id, chat_id).await;
                handle_chat_message(state, session_id, user_id, text, local_agent, &chat_id).await;
            }
            None
        }
        ClientMessage::AiReply { label, text, chat_id } => {
            let chat_id = crate::chats::known(state, session_id, chat_id).await;
            handle_ai_reply(state, session_id, user_id, label, crate::guard::clean_chat(&text), &chat_id).await;
            None
        }
        ClientMessage::ChatNew { id, title } => {
            match crate::chats::create(state, session_id, user_id, &id, &title).await {
                Ok(()) => crate::chats::broadcast(state, session_id).await,
                Err(reason) => return Some(json!({"type": "chat_refused", "id": id, "reason": reason})),
            }
            None
        }
        ClientMessage::ChatRename { id, title } => {
            match crate::chats::rename(state, session_id, &id, &title).await {
                Ok(()) => crate::chats::broadcast(state, session_id).await,
                Err(reason) => return Some(json!({"type": "chat_refused", "id": id, "reason": reason})),
            }
            None
        }
        ClientMessage::ChatClose { id } => {
            let owner = is_session_owner(state, session_id, user_id).await;
            match crate::chats::close(state, session_id, user_id, owner, &id).await {
                Ok(()) => crate::chats::broadcast(state, session_id).await,
                Err(reason) => return Some(json!({"type": "chat_refused", "id": id, "reason": reason})),
            }
            None
        }
        // The payload's `sender` is ignored in favor of the authenticated
        // user, same as chat, so presence can't be spoofed and every client
        // agrees on one id per person.
        ClientMessage::FileOpen { path } => {
            let path: String = path.chars().take(400).collect();
            state
                .hub
                .set_presence(session_id, user_id, path.clone())
                .await;
            state
                .hub
                .broadcast(
                    session_id,
                    &json!({"type": "file_open", "sender": user_id, "path": path}),
                )
                .await;
            None
        }
        ClientMessage::FileSave {
            path,
            content,
            origin,
            base_hash,
        } => {
            // Secret files, files holding keys, oversized files and paths
            // outside the project stop here; only the sender hears why.
            if let Some(reason) = crate::guard::file_refusal(&path, &content) {
                return Some(crate::guard::notice(&reason));
            }
            // What an install or a build left behind is taken and dropped:
            // the sender hears "done" and sends no more of it, and nobody
            // else gets thousands of files they never asked for.
            if crate::guard::is_build_leftover(&path) {
                return Some(json!({"type": "file_accepted", "path": path, "hash": crate::patch::content_hash(&content)}));
            }
            let lane = state.hub.lane(session_id, connection_id).await;
            // A session holds only so much: past that the sender is told
            // once, and what was already shared stays as it is.
            if let Err(first) = state.hub.room_for_file(session_id, &lane, &path, content.len()).await {
                return first.then(|| crate::guard::notice(SESSION_FULL));
            }
            // A starting point (the committed version, sent the first time
            // someone shares a file) only counts while the team has no copy:
            // over a teammate's change it would quietly undo it, and the
            // sender's change built on it would then win without a merge.
            if origin.as_deref() == Some("share") && state.hub.get_file_in(session_id, &lane, &path).await.is_some() {
                return None;
            }
            if let Some(base_hash) = base_hash
                && let Some(known) = state.hub.get_file_in(session_id, &lane, &path).await
                && known != content
                && crate::patch::content_hash(&known) != base_hash
            {
                return Some(json!({"type": "file_resend", "path": path, "known": true}));
            }
            let accepted = json!({"type": "file_accepted", "path": path, "hash": crate::patch::content_hash(&content)});
            handle_file_save_message(state, session_id, user_id, connection_id, &lane, path, content, origin, None).await;
            Some(accepted)
        }
        ClientMessage::FileDelete { path, base_hash } => {
            if !crate::guard::is_safe_relative_path(&path) {
                return None;
            }
            let lane = state.hub.lane(session_id, connection_id).await;
            // Nothing of that name here: nothing to remove, nobody to tell.
            let known = state.hub.get_file_in(session_id, &lane, &path).await?;
            if crate::patch::content_hash(&known) != base_hash {
                return Some(json!({"type": "file_delete_refused", "path": path}));
            }
            state.hub.remove_file_in(session_id, &lane, &path).await;
            // History keeps its versions, and knows it's gone from here on,
            // so putting the project back to a later moment doesn't return it.
            if let Err(error) = crate::history::record_removal(&state.pool, session_id, &path, lane.history_key()).await {
                eprintln!("history: noting the removal of {path} for {session_id} failed: {error}");
            }
            // The session's list of changes no longer names it, now or after a restart.
            persist_changes(state, session_id).await;
            state
                .hub
                .broadcast_in_lane(session_id, &lane, &json!({"type": "file_deleted", "path": path, "user_id": user_id, "hash": base_hash}))
                .await;
            None
        }
        ClientMessage::FilePatch {
            path,
            base_hash,
            hash,
            patch,
            origin,
        } => {
            let lane = state.hub.lane(session_id, connection_id).await;
            let Some(known) = state.hub.get_file_in(session_id, &lane, &path).await else {
                return Some(json!({"type": "file_resend", "path": path, "known": false}));
            };
            let resend = json!({"type": "file_resend", "path": path, "known": true});
            if crate::patch::content_hash(&known) != base_hash {
                return Some(resend);
            }
            let Some(content) = crate::patch::apply(&known, &patch) else {
                return Some(resend);
            };
            if crate::patch::content_hash(&content) != hash {
                return Some(resend);
            }
            if let Some(reason) = crate::guard::file_refusal(&path, &content) {
                return Some(crate::guard::notice(&reason));
            }
            let accepted = json!({"type": "file_accepted", "path": path, "hash": hash});
            handle_file_save_message(state, session_id, user_id, connection_id, &lane, path, content, origin, Some((base_hash, hash, patch)))
                .await;
            Some(accepted)
        }
        ClientMessage::SetBranch { branch, share_across } => {
            let (lane, main_branch) = state.hub.set_branch(session_id, connection_id, &branch, share_across).await;
            let branch = clean_branch(&branch);
            state
                .hub
                .broadcast(
                    session_id,
                    &json!({"type": "branch_info", "user_id": user_id, "branch": branch, "main_branch": main_branch}),
                )
                .await;
            Some(json!({"type": "branch_set", "branch": branch, "main_branch": main_branch, "main_lane": lane == Lane::Main}))
        }
        ClientMessage::FileFetch { path, sender, origin } => {
            if !crate::guard::is_safe_relative_path(&path) || crate::guard::is_sensitive_path(&path) {
                return None;
            }
            let lane = state.hub.lane(session_id, connection_id).await;
            let content = state.hub.get_file_in(session_id, &lane, &path).await?;
            // Without a named change, it's the newest version: say whose.
            let (sender, origin) = match sender {
                Some(sender) => (sender, origin),
                None => crate::history::versions(&state.pool, session_id, Some(&path), lane.history_key(), 1)
                    .await
                    .ok()
                    .and_then(|versions| versions.into_iter().next())
                    .map(|newest| (newest.user_id, newest.origin))
                    .unwrap_or_default(),
            };
            Some(json!({
                "type": "file_saved",
                "path": path,
                "sender": sender,
                "origin": origin,
                "content": content,
            }))
        }
        ClientMessage::ChatReopen { id } => {
            let owner = is_session_owner(state, session_id, user_id).await;
            match crate::chats::reopen(state, session_id, user_id, owner, &id).await {
                Ok(()) => crate::chats::broadcast(state, session_id).await,
                Err(reason) => return Some(json!({"type": "chat_refused", "id": id, "reason": reason})),
            }
            None
        }
        ClientMessage::ChatSince { chat_id, after_id } => {
            let chat_id = chat_id.unwrap_or_default();
            // Always answered, an empty answer when the lookup fails: the
            // asker holds live messages of this chat until it arrives.
            let (messages, has_more) = match load_chat_since(state, session_id, &chat_id, after_id).await {
                Ok(found) => found,
                Err(error) => {
                    eprintln!("ws: chat_since failed in session {session_id}: {error}");
                    (Vec::new(), false)
                }
            };
            Some(json!({
                "type": "chat_since",
                "chat_id": chat_id,
                "after_id": after_id,
                "messages": messages,
                "has_more": has_more,
            }))
        }
        ClientMessage::ChatHistory { before_id, limit, chat_id } => {
            let limit = limit.unwrap_or(SNAPSHOT_CHAT_LIMIT).clamp(1, MAX_CHAT_PAGE);
            let chat_id = chat_id.unwrap_or_default();
            match load_chat_page(state, session_id, &chat_id, Some(before_id), limit).await {
                Ok((messages, has_more)) => Some(json!({
                    "type": "chat_page",
                    "chat_id": chat_id,
                    "before_id": before_id,
                    "messages": messages,
                    "has_more": has_more,
                })),
                Err(error) => {
                    eprintln!("ws: chat_history failed in session {session_id}: {error}");
                    None
                }
            }
        }
        ClientMessage::CatchUpRequest { root } => {
            let lane = state.hub.lane(session_id, connection_id).await;
            // What installs and builds left behind in an older session's
            // files is never offered: an app that asked for all of it could
            // not keep up, and got none of the real files.
            let mut current = state.hub.files_in(session_id, &lane).await;
            current.retain(|path, _| !crate::guard::is_build_leftover(path));
            let entries = crate::catchup::manifest(&current);
            let server_root = crate::catchup::root(entries.iter().map(|entry| (entry.path.as_str(), entry.hash.as_str())));
            if root.as_deref() == Some(server_root.as_str()) {
                return Some(json!({"type": "catch_up_manifest", "up_to_date": true, "root": server_root, "files": []}));
            }
            Some(json!({"type": "catch_up_manifest", "up_to_date": false, "root": server_root, "files": entries}))
        }
        ClientMessage::CatchUpFetch { files } => {
            let lane = state.hub.lane(session_id, connection_id).await;
            let files: Vec<_> = files.into_iter().take(MAX_FETCH_FILES).collect();
            let wanted: Vec<&str> = files.iter().map(|want| want.path.as_str()).collect();
            let current = state.hub.some_files_in(session_id, &lane, &wanted).await;
            let mut sent = Vec::new();
            // Asked for, and not among the team's files: the app says so,
            // rather than waiting for a file that isn't coming.
            let mut missing = Vec::new();
            for want in files {
                let Some(content) = current.get(&want.path) else {
                    missing.push(want.path);
                    continue;
                };
                if crate::guard::is_build_leftover(&want.path) || crate::guard::file_refusal(&want.path, content).is_some() {
                    continue;
                }
                sent.push(json!({
                    "path": want.path,
                    "hash": crate::patch::content_hash(content),
                    "parts": crate::catchup::recipe(content, &want.have),
                }));
            }
            Some(json!({"type": "catch_up_files", "files": sent, "missing": missing}))
        }
        ClientMessage::FilesRequest => {
            let lane = state.hub.lane(session_id, connection_id).await;
            let mut current = state.hub.files_in(session_id, &lane).await;
            current.retain(|path, _| !crate::guard::is_build_leftover(path));
            let (files, truncated) = files_for_catch_up(current);
            Some(json!({"type": "session_files", "files": files, "truncated": truncated}))
        }
        ClientMessage::FileBlob { path, data } => {
            share_blob(state, session_id, user_id, connection_id, path, data, ONE_MESSAGE_BLOB_CHARS).await
        }
        ClientMessage::FileBlobPart { path, hash, index, total, data } => {
            let data = match state.hub.take_blob_part(connection_id, &path, &hash, index, total, &data) {
                BlobPart::More => return None,
                BlobPart::Refused(reason) => return Some(crate::guard::notice(&reason)),
                BlobPart::Whole(data) => data,
            };
            // Put together, it has to be the file the sender named.
            if crate::patch::content_hash(&data) != hash {
                return Some(crate::guard::notice(&format!("Not shared: {path} didn't arrive whole.")));
            }
            share_blob(state, session_id, user_id, connection_id, path, data, MAX_BLOB_CHARS).await
        }
        ClientMessage::BlobsRequest => {
            let lane = state.hub.lane(session_id, connection_id).await;
            let rows: Vec<(String, String, i64)> =
                sqlx::query_as("SELECT path, hash, size FROM session_blobs WHERE session_id = ? AND lane = ? ORDER BY path")
                    .bind(session_id)
                    .bind(lane.history_key())
                    .fetch_all(&state.pool)
                    .await
                    .unwrap_or_default();
            let files: Vec<serde_json::Value> =
                rows.into_iter().map(|(path, hash, size)| json!({"path": path, "hash": hash, "size": size})).collect();
            Some(json!({"type": "session_blobs", "files": files}))
        }
        ClientMessage::BlobGet { path } => {
            let lane = state.hub.lane(session_id, connection_id).await;
            let row: Option<(String, String, i64, String)> = sqlx::query_as(
                "SELECT content, hash, size, user_id FROM session_blobs WHERE session_id = ? AND lane = ? AND path = ?",
            )
            .bind(session_id)
            .bind(lane.history_key())
            .bind(&path)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
            let (mut data, hash, size, sender) = row?;
            let mut conn = state.pool.acquire().await.ok()?;
            crate::store::open_texts(&mut conn, session_id, BLOB_TEXT, [&mut data]).await.ok()?;
            // Opened text that no longer matches its version can't be given out as that version.
            if crate::patch::content_hash(&data) != hash {
                return Some(crate::guard::notice(&format!("{path} couldn't be read back from the session.")));
            }
            let mut messages = blob_messages(&path, &data, &hash, size, &sender);
            // One message is the reply. Parts go out one after another on
            // this connection's own line, so they arrive in order.
            if messages.len() == 1 {
                return messages.pop();
            }
            for message in messages {
                if !state.hub.send_to_connection(session_id, connection_id, &message).await {
                    break;
                }
            }
            None
        }
        ClientMessage::AssignTasks => {
            team::request_assignment(state, session_id, user_id).await;
            None
        }
        ClientMessage::EndSession => {
            if !is_session_owner(state, session_id, user_id).await {
                return Some(crate::guard::notice("Only the session owner can end the session."));
            }
            if let Err(error) =
                sqlx::query("UPDATE sessions SET ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ? AND ended_at IS NULL")
                    .bind(session_id)
                    .execute(&state.pool)
                    .await
            {
                eprintln!("ws: ending session {session_id} failed: {error}");
                return Some(crate::guard::notice("The session couldn't be ended. Try again."));
            }
            // Everyone hears it, then the live session is gone: connections
            // close once they have been told.
            state.hub.broadcast(session_id, &json!({"type": "session_ended", "user_id": user_id})).await;
            state.hub.end_session(session_id).await;
            None
        }
        ClientMessage::SetAgentListens { on } => {
            if !is_session_owner(state, session_id, user_id).await {
                return Some(json!({
                    "type": "chat",
                    "sender": AGENT_USER_ID,
                    "text": "Only the session owner can change whether the team agent follows the chat.",
                }));
            }
            if let Err(error) = sqlx::query("UPDATE sessions SET agent_listens = ? WHERE id = ?")
                .bind(on)
                .bind(session_id)
                .execute(&state.pool)
                .await
            {
                eprintln!("ws: saving agent_listens for {session_id} failed: {error}");
                return None;
            }
            state
                .hub
                .broadcast(session_id, &json!({"type": "agent_listens", "on": on}))
                .await;
            None
        }
        ClientMessage::PreviewStart { port } => {
            if port == 0 {
                return None;
            }
            let token = state.previews.start(session_id, user_id, port);
            state
                .hub
                .broadcast(
                    session_id,
                    &json!({"type": "preview", "user_id": user_id, "port": port, "token": token}),
                )
                .await;
            None
        }
        ClientMessage::PreviewStop => {
            stop_preview(state, session_id, user_id).await;
            None
        }
        ClientMessage::PreviewChanged => {
            state.previews.notify_changed(session_id, user_id);
            None
        }
        ClientMessage::PreviewResponse { id, reply } => {
            if state.preview_routing.is_sharer(id, session_id, user_id) {
                state.previews.complete(id, reply);
            }
            None
        }
        ClientMessage::AgentCollision { path, symbols, holder } => {
            state.hub.record_agent_collision(session_id).await;
            state
                .hub
                .broadcast(
                    session_id,
                    &json!({
                        "type": "agent_collision",
                        "user_id": user_id,
                        "path": path,
                        "symbols": symbols,
                        "holder": holder,
                    }),
                )
                .await;
            None
        }
        ClientMessage::SetClaims { claims } => {
            let claims = state.hub.set_claims(session_id, user_id, claims).await;
            state
                .hub
                .broadcast(session_id, &json!({"type": "claims", "claims": claims}))
                .await;
            None
        }
        ClientMessage::ClaimRequest { request_id, claim } => match state.hub.request_claim(session_id, user_id, claim).await {
            Ok(claims) => {
                // Everyone learns about it now, not on the next claims tick.
                state
                    .hub
                    .broadcast(session_id, &json!({"type": "claims", "claims": claims}))
                    .await;
                Some(json!({"type": "claim_reply", "request_id": request_id, "granted": true}))
            }
            Err(holder) => Some(json!({
                "type": "claim_reply",
                "request_id": request_id,
                "granted": false,
                "holder": holder,
            })),
        },
        ClientMessage::TaskUpdate { id, status } => {
            team::update_task_status(state, session_id, user_id, &id, &status).await;
            None
        }
        ClientMessage::TaskAssign { id, assignee } => {
            team::assign_task(state, session_id, user_id, &id, assignee.as_deref()).await;
            None
        }
        ClientMessage::Track { ahead, behind, commits, work } => {
            let (ahead, behind) = (ahead.min(9_999), behind.min(9_999));
            let commits = commits.map(|[ahead, behind]| [ahead.min(9_999), behind.min(9_999)]);
            let work = work.map(BranchWork::cleaned).filter(|work| !work.is_empty());
            if state.hub.set_track(session_id, user_id, ahead, behind, commits, work.clone()).await {
                state
                    .hub
                    .broadcast(
                        session_id,
                        &json!({"type": "track", "user_id": user_id, "ahead": ahead, "behind": behind, "commits": commits, "work": work}),
                    )
                    .await;
            }
            None
        }
        ClientMessage::AgentActivity {
            status,
            detail,
            task_id,
        } => {
            let activity = status.map(|status| AgentActivity {
                status,
                detail,
                task_id,
            });
            state
                .hub
                .set_agent_activity(session_id, user_id, activity.clone())
                .await;
            state
                .hub
                .broadcast(
                    session_id,
                    &json!({"type": "agent_activity", "user_id": user_id, "activity": activity}),
                )
                .await;
            None
        }
        ClientMessage::FileConflict { path, with, resolved } => {
            if crate::guard::is_safe_relative_path(&path) {
                let with: Option<String> = with.map(|with| trimmed(&with, 80));
                state
                    .hub
                    .broadcast(
                        session_id,
                        &json!({"type": "file_conflict", "path": path, "user_id": user_id, "with": with, "resolved": resolved}),
                    )
                    .await;
            }
            None
        }
        ClientMessage::FilePreview { path, outline } => {
            if crate::guard::is_safe_relative_path(&path) && !crate::guard::is_sensitive_path(&path) {
                let outline: Vec<String> = outline
                    .iter()
                    .take(40)
                    .map(|line| crate::guard::redact_secrets(&trimmed(line, 200)))
                    .filter(|line| !line.is_empty())
                    .collect();
                state
                    .hub
                    .broadcast(
                        session_id,
                        &json!({"type": "file_preview", "path": path, "user_id": user_id, "outline": outline}),
                    )
                    .await;
            }
            None
        }
        ClientMessage::AgentIntent { path, agent, changes } => {
            if crate::guard::is_safe_relative_path(&path) && !crate::guard::is_sensitive_path(&path) {
                let changes: Vec<serde_json::Value> = changes
                    .iter()
                    .take(MAX_INTENT_CHANGES)
                    .filter(|change| !change.name.trim().is_empty())
                    .map(|change| {
                        json!({
                            "name": trimmed(&change.name, 100),
                            "old": crate::guard::redact_secrets(&trimmed(&change.old, 300)),
                            "new": change.new.as_deref().map(|new| crate::guard::redact_secrets(&trimmed(new, 300))),
                        })
                    })
                    .collect();
                if !changes.is_empty() {
                    let agent = trimmed(&agent, 60);
                    state
                        .hub
                        .broadcast(
                            session_id,
                            &json!({"type": "agent_intent", "path": path, "user_id": user_id, "agent": agent, "changes": changes}),
                        )
                        .await;
                }
            }
            None
        }
        ClientMessage::IntentHold { to, path, names } => {
            if crate::guard::is_safe_relative_path(&path) && to != user_id && !to.trim().is_empty() {
                let names: Vec<String> = names.iter().take(MAX_INTENT_CHANGES).map(|name| trimmed(name, 100)).collect();
                state
                    .hub
                    .broadcast(
                        session_id,
                        &json!({"type": "intent_hold", "path": path, "user_id": user_id, "to": trimmed(&to, 100), "names": names}),
                    )
                    .await;
            }
            None
        }
        ClientMessage::FileAck { path, applied } => {
            if crate::guard::is_safe_relative_path(&path) {
                state
                    .hub
                    .broadcast(
                        session_id,
                        &json!({"type": "file_ack", "path": path, "user_id": user_id, "applied": applied}),
                    )
                    .await;
            }
            None
        }
        ClientMessage::PinDecision { text, replaces, check } => {
            if check && replaces.is_none() {
                let current = crate::memory::decisions(&state.pool, session_id).await;
                let related = crate::memory::related_decisions(&text, &current);
                if !related.is_empty() {
                    let text = crate::memory::clean_decision(&text).unwrap_or_default();
                    return Some(json!({"type": "decision_check", "text": text, "related": related}));
                }
            }
            match crate::memory::pin(&state.pool, session_id, user_id, &text, replaces).await {
                Ok(_) => {
                    let decisions = crate::memory::decisions(&state.pool, session_id).await;
                    state.hub.broadcast(session_id, &json!({"type": "decisions", "decisions": decisions})).await;
                    None
                }
                Err(reason) => Some(json!({"type": "error", "message": reason})),
            }
        }
        ClientMessage::UnpinDecision { id } => {
            crate::memory::unpin(&state.pool, session_id, id).await;
            let decisions = crate::memory::decisions(&state.pool, session_id).await;
            state.hub.broadcast(session_id, &json!({"type": "decisions", "decisions": decisions})).await;
            None
        }
        ClientMessage::FlagContext { key, note } => {
            if let Err(reason) = crate::memory::flag(&state.pool, session_id, user_id, &key, note.as_deref()).await {
                return Some(json!({"type": "error", "message": reason}));
            }
            let flags = crate::memory::flags(&state.pool, session_id).await;
            state.hub.broadcast(session_id, &json!({"type": "context_flags", "flags": flags})).await;
            // A wrong summary is rewritten with the correction; until then
            // clients keep it from their agents.
            if key.trim() == "digest" {
                let state = state.clone();
                let session_id = session_id.to_string();
                let note = note.unwrap_or_default();
                tokio::spawn(async move {
                    if let Err(error) = crate::team::correct_digest(&state, &session_id, &note).await {
                        eprintln!("team: correcting the summary in {session_id} failed: {error}");
                    }
                });
            }
            None
        }
        ClientMessage::UnflagContext { key } => {
            crate::memory::unflag(&state.pool, session_id, key.trim()).await;
            let flags = crate::memory::flags(&state.pool, session_id).await;
            state.hub.broadcast(session_id, &json!({"type": "context_flags", "flags": flags})).await;
            None
        }
        ClientMessage::AgentRun { run_id, agent, goal, status, files, summary, remember, tokens } => {
            let mut run = clean_agent_run(user_id, &run_id, &agent, &goal, &status, &files, summary.as_deref(), remember)?;
            run.tokens = tokens;
            let run = state.hub.record_agent_run(session_id, run).await?;
            state.hub.broadcast(session_id, &json!({"type": "agent_run", "run": run})).await;
            save_agent_run(&state.pool, session_id, &run).await;
            // A run started from Slack or Jira answers there too.
            crate::outside::note_run(state, session_id, &run).await;
            None
        }
        ClientMessage::AgentRunReview { user_id: owner_id, run_id, verdict, note } => {
            if !AGENT_RUN_VERDICTS.contains(&verdict.as_str()) {
                return None;
            }
            let run_id = clean_run_id(&run_id)?;
            let review = RunReview {
                reviewer_id: user_id.to_string(),
                verdict,
                note: note.map(|note| trimmed(&note, 500)).filter(|note| !note.is_empty()),
                at: chrono::Utc::now().to_rfc3339(),
            };
            match state.hub.review_agent_run(session_id, &owner_id, &run_id, review).await {
                Ok(run) => {
                    state.hub.broadcast(session_id, &json!({"type": "agent_run", "run": run})).await;
                    save_agent_run(&state.pool, session_id, &run).await;
                    None
                }
                Err(reason) => Some(json!({"type": "error", "message": reason})),
            }
        }
        ClientMessage::AgentStep { agent, kind, text, path, remember, run_id } => {
            let (agent, kind, text, path) = clean_agent_step(&agent, &kind, &text, path.as_deref())?;
            let run_id = run_id.as_deref().and_then(clean_run_id);
            let at = chrono::Utc::now();
            let step = json!({
                "type": "agent_step",
                "user_id": user_id,
                "agent": agent,
                "kind": kind,
                "text": text,
                "path": path,
                "run_id": run_id,
                "at": at.to_rfc3339(),
            });
            let step = state.hub.record_agent_step(session_id, user_id, step).await?;
            state.hub.broadcast(session_id, &step).await;
            // Kept steps are stored sealed with the session's key.
            if remember
                && let Err(error) = async {
                    let mut conn = state.pool.acquire().await?;
                    let sealed = crate::store::seal_text(&mut conn, session_id, STEP_TEXT, &text).await?;
                    sqlx::query(
                        "INSERT INTO agent_steps (session_id, user_id, agent, kind, text, path, run_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(session_id)
                    .bind(user_id)
                    .bind(&agent)
                    .bind(&kind)
                    .bind(&sealed)
                    .bind(&path)
                    .bind(&run_id)
                    .bind(at)
                    .execute(&mut *conn)
                    .await
                }
                .await
            {
                eprintln!("ws: saving an agent step for {session_id} failed: {error}");
            }
            None
        }
        ClientMessage::CursorMoved { path, row } => {
            state
                .hub
                .broadcast(
                    session_id,
                    &json!({
                        "type": "cursor_moved",
                        "sender": user_id,
                        "path": path,
                        "row": row,
                    }),
                )
                .await;
            None
        }
        ClientMessage::BufferJoin { path } => {
            if !crate::guard::is_safe_relative_path(&path) || crate::guard::is_sensitive_path(&path) {
                return Some(crate::guard::notice(&format!("Not shared live: {path} is a file that usually holds keys or passwords.")));
            }
            // Live typing works on one shared copy, the main lane's: on
            // another branch, files move when they're saved.
            if state.hub.lane(session_id, connection_id).await != Lane::Main {
                return Some(crate::guard::notice(&format!(
                    "Not shared live: you're on another branch than the session's main one, so {path} syncs when you save it."
                )));
            }
            // A tab someone left open on a file the team removed must not
            // bring it back with what that tab still shows. It is the team's
            // again once someone saves a file of that name.
            if state.hub.get_file_in(session_id, &Lane::Main, &path).await.is_none()
                && crate::history::is_removed(&state.pool, session_id, &path, Lane::Main.history_key()).await
            {
                return None;
            }
            match state.hub.join_buffer(session_id, user_id, &path).await {
                Ok(join) => Some(json!({
                    "type": "buffer_joined",
                    "path": path,
                    "replica_id": join.replica_id.as_u16(),
                    "text": join.text,
                    "base_text": join.base_text,
                    "operations": join.operations,
                    "replica_authors": join.replica_authors,
                    "agent_edits": join.agent_edits,
                })),
                Err(error) => {
                    eprintln!("ws: buffer_join failed for {path} in session {session_id}: {error}");
                    None
                }
            }
        }
        ClientMessage::BufferOp { path, op, origin } => {
            if !crate::guard::is_safe_relative_path(&path) || crate::guard::is_sensitive_path(&path) {
                return None;
            }
            if state.hub.lane(session_id, connection_id).await != Lane::Main {
                return None;
            }
            let previous_text = state
                .hub
                .get_file(session_id, &path)
                .await
                .unwrap_or_default();
            let origin = normalized_origin(origin.as_deref());
            let operation: text::Operation = op.clone().into();
            if let Some(change) = state
                .hub
                .apply_buffer_op(session_id, &path, user_id, origin, operation)
                .await
            {
                state
                    .hub
                    .broadcast(
                        session_id,
                        &json!({"type": "buffer_op", "path": path, "sender": user_id, "origin": origin, "op": op}),
                    )
                    .await;
                if let Some(change) = change {
                    state
                        .hub
                        .broadcast(session_id, &json!({"type": "file_change", "change": change}))
                        .await;
                    persist_changes(state, session_id).await;
                }
                let new_text = state
                    .hub
                    .get_file(session_id, &path)
                    .await
                    .unwrap_or_default();
                check_work_lane(state, session_id, &path, user_id).await;
                trigger_watcher(state, session_id, &path, &previous_text, &new_text).await;
            }
            None
        }
    }
}

/// One rebuild of a session at a time: after a restart every member
/// reconnects at once, and each would otherwise read the whole session back.
fn rehydrating(session_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static TURNS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> = std::sync::OnceLock::new();
    let mut turns = TURNS.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // Entries nobody is waiting on any more are dropped as others arrive.
    turns.retain(|_, turn| std::sync::Arc::strong_count(turn) > 1);
    turns.entry(session_id.to_string()).or_default().clone()
}

/// How far before a checkpoint the history is still read from: slack for
/// clocks, never the reason a save is missed.
const CHECKPOINT_SLACK: chrono::Duration = chrono::Duration::seconds(60);

/// Brings back the files of a freshly-created, still-empty session channel:
/// what lets a session survive a *server* restart (a deploy, a crash), as
/// opposed to `Hub::remove_peer`'s doc comment, which covers everyone merely
/// disconnecting while the process stays up.
///
/// Two stored things make the session whole again. Its newest automatic
/// checkpoint (see `checkpoint.rs`) holds every file as of a moment up to
/// five minutes back, live typing included. The version history holds every
/// save since, each recorded before its sender was told it arrived, and the
/// files removed since. Together: nothing a person was told is shared goes
/// missing, and no teammate's copy is handed an older version to take.
/// Branch lanes come back from the history alone.
///
/// A no-op whenever the channel already has files, so a slow read never
/// races a channel that's already live.
async fn rehydrate_session(state: &AppState, session_id: &str) {
    if state.hub.has_files(session_id).await {
        return;
    }
    let turn = rehydrating(session_id);
    let _turn = turn.lock().await;
    if state.hub.has_files(session_id).await {
        return;
    }
    let row: Option<(String, Option<String>, chrono::DateTime<chrono::Utc>)> = match sqlx::query_as(
        "SELECT content, files, created_at FROM execution_plans WHERE session_id = ? AND status = 'checkpoint' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(row) => row,
        Err(error) => {
            eprintln!("ws: checkpoint lookup failed for session {session_id}: {error}");
            None
        }
    };
    let mut files: HashMap<String, String> = HashMap::new();
    let mut blueprint = String::new();
    let mut taken_at = None;
    if let Some((content, Some(files_json), created_at)) = row {
        let loaded = match state.pool.acquire().await {
            Ok(mut conn) => crate::history::snapshot_load(&mut conn, session_id, &files_json).await,
            Err(error) => Err(error),
        };
        match loaded {
            Ok(loaded) => {
                files = loaded;
                taken_at = Some(created_at);
                // `content` is the sentinel string when the blueprint was
                // empty at checkpoint time (see `checkpoint::write_checkpoint`):
                // that is "no blueprint", not text to put back.
                if content != "Automatic checkpoint" {
                    blueprint = content;
                }
            }
            // Unreadable: the history alone is read, from its start.
            Err(error) => eprintln!("ws: couldn't read the checkpoint of session {session_id}: {error}"),
        }
    }
    let since = taken_at.map(|at| (at - CHECKPOINT_SLACK).to_rfc3339());
    let mut branch_files = HashMap::new();
    match crate::history::newest_files(&state.pool, session_id, since.as_deref()).await {
        Ok((mut lanes, removed)) => {
            for path in removed {
                files.remove(&path);
            }
            files.extend(lanes.remove("").unwrap_or_default());
            branch_files = lanes;
        }
        Err(error) => eprintln!("ws: couldn't read back the saves of session {session_id}: {error}"),
    }
    if files.is_empty() && branch_files.is_empty() {
        return;
    }
    state.hub.seed_files_if_empty(session_id, files, branch_files, blueprint).await;
}

/// True if `user_id` owns `session_id` — the same owner-authority check
/// `handlers::require_session_owner` applies to the HTTP plan endpoints,
/// duplicated here rather than shared because that function lives in a
/// different module and returns an HTTP-flavored `AppError` on failure,
/// not a plain bool a chat-trigger gate can branch on directly.
async fn is_session_owner(state: &AppState, session_id: &str, user_id: &str) -> bool {
    let owner_id: Option<String> = sqlx::query_scalar("SELECT owner_id FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or_default();
    owner_id.as_deref() == Some(user_id)
}

/// Returns up to `limit` messages older than `before_id` (or the newest
/// ones), oldest first, and whether even older ones exist.
async fn load_chat_page(
    state: &AppState,
    session_id: &str,
    chat_id: &str,
    before_id: Option<i64>,
    limit: i64,
) -> anyhow::Result<(Vec<ChatMessage>, bool)> {
    let mut rows: Vec<ChatMessage> = sqlx::query_as(
        "SELECT id, sender, text, author, chat_id FROM chat_messages \
         WHERE session_id = ? AND chat_id = ? AND id < ? ORDER BY id DESC LIMIT ?",
    )
    .bind(session_id)
    .bind(chat_id)
    .bind(before_id.unwrap_or(i64::MAX))
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    rows.reverse();
    let mut conn = state.pool.acquire().await?;
    crate::store::open_texts(&mut conn, session_id, CHAT_TEXT, rows.iter_mut().map(|row| &mut row.text)).await?;
    Ok((rows, has_more))
}

/// What was said in one chat after `after_id`, oldest first: what someone
/// who was disconnected for a moment missed. One page of it, and whether
/// more follows.
async fn load_chat_since(
    state: &AppState,
    session_id: &str,
    chat_id: &str,
    after_id: i64,
) -> anyhow::Result<(Vec<ChatMessage>, bool)> {
    let mut rows: Vec<ChatMessage> = sqlx::query_as(
        "SELECT id, sender, text, author, chat_id FROM chat_messages \
         WHERE session_id = ? AND chat_id = ? AND id > ? ORDER BY id LIMIT ?",
    )
    .bind(session_id)
    .bind(chat_id)
    .bind(after_id)
    .bind(MAX_CHAT_PAGE + 1)
    .fetch_all(&state.pool)
    .await?;
    let has_more = rows.len() as i64 > MAX_CHAT_PAGE;
    rows.truncate(MAX_CHAT_PAGE as usize);
    let mut conn = state.pool.acquire().await?;
    crate::store::open_texts(&mut conn, session_id, CHAT_TEXT, rows.iter_mut().map(|row| &mut row.text)).await?;
    Ok((rows, has_more))
}

/// A line from the team's AI that isn't kept, in the chat it answers.
fn agent_notice(chat_id: &str, text: &str) -> serde_json::Value {
    let mut payload = json!({"type": "chat", "sender": AGENT_USER_ID, "text": text});
    if !chat_id.is_empty() {
        payload["chat_id"] = json!(chat_id);
    }
    payload
}

/// Stores a chat message durably, adds it to the in-memory window agents
/// read from, and broadcasts it to the session. Every chat message the
/// server sends goes through here, so the stored history is complete.
pub async fn post_chat(
    state: &AppState,
    session_id: &str,
    sender: &str,
    text: String,
    author: Option<String>,
) -> ChatMessage {
    post_chat_in(state, session_id, "", sender, text, author).await
}

/// The same, in one chat of the session ("" is the first one).
pub async fn post_chat_in(
    state: &AppState,
    session_id: &str,
    chat_id: &str,
    sender: &str,
    text: String,
    author: Option<String>,
) -> ChatMessage {
    let chat_lock = state.hub.chat_lock(session_id);
    let ordering = chat_lock.lock().await;
    // Stored sealed with the session's key; everyone in the session still
    // gets the plain text below, over the encrypted connection.
    let id = async {
        let mut conn = state.pool.acquire().await?;
        let sealed = crate::store::seal_text(&mut conn, session_id, CHAT_TEXT, &text).await?;
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO chat_messages (session_id, chat_id, sender, author, text) VALUES (?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(session_id)
        .bind(chat_id)
        .bind(sender)
        .bind(&author)
        .bind(&sealed)
        .fetch_one(&mut *conn)
        .await
    }
    .await
    .unwrap_or_else(|error| {
        eprintln!("ws: storing chat message in session {session_id} failed: {error}");
        0
    });
    let message = ChatMessage {
        id,
        sender: sender.to_string(),
        text,
        author,
        chat_id: chat_id.to_string(),
    };
    state
        .hub
        .push_chat_message(session_id, message.clone())
        .await;
    let mut payload = json!({"type": "chat", "id": message.id, "sender": message.sender, "text": message.text});
    if !chat_id.is_empty() {
        payload["chat_id"] = json!(chat_id);
    }
    if let Some(author) = &message.author {
        payload["author"] = json!(author);
    }
    state.hub.broadcast(session_id, &payload).await;
    drop(ordering);
    team::maybe_refresh_digest(state, session_id, message.id).await;
    message
}

async fn handle_chat_message(
    state: &AppState,
    session_id: &str,
    user_id: &str,
    text: String,
    local_agent: bool,
    chat_id: &str,
) {
    let message = post_chat_in(state, session_id, chat_id, user_id, text, None).await;

    // Never let the agent's own messages re-trigger it. "@agent blueprint"
    // generates/replaces the shared blueprint; any other "@agent" mention is
    // a normal reply. Plain human-to-human chat does nothing either way.
    if message.sender == AGENT_USER_ID {
        return;
    }
    let lowered = message.text.to_lowercase();
    if lowered.contains("@agent blueprint") {
        // This path spends the server's own shared key and writes the
        // reference live with no approval step — reserved for the session
        // owner, who's the one actually spending that money and the one
        // with commit authority anyway. Anyone else gets routed to the
        // client's own BYOK generate-reference flow (create_plan +
        // owner approve), which is the one place non-owners can propose a
        // reference update at all.
        if !is_session_owner(state, session_id, user_id).await {
            state
                .hub
                .broadcast(
                    session_id,
                    &agent_notice(
                        chat_id,
                        "Only the session owner can regenerate the reference from chat. Use the Generate Reference button to propose one with your own key for the owner to approve.",
                    ),
                )
                .await;
            return;
        }
        let state = state.clone();
        let session_id = session_id.to_string();
        let chat_id = chat_id.to_string();
        tokio::spawn(async move {
            agent::run_blueprint_job(state, session_id, chat_id).await;
        });
    } else if lowered.contains("@agent triage") {
        // Triage reviews every synced file in the session at once (not
        // just whatever the requester has open), which only the server
        // can assemble today — see agent::handle_triage_request. That
        // means this spends the shared key the same way "@agent
        // blueprint" does, so it gets the same owner-only gate and for
        // the same reason: whoever's about to decide what the group
        // commits to is the one who should be triggering (and paying
        // for) the review that informs that decision.
        if !is_session_owner(state, session_id, user_id).await {
            state
                .hub
                .broadcast(session_id, &agent_notice(chat_id, "Only the session owner can run a triage review."))
                .await;
            return;
        }
        let state = state.clone();
        let session_id = session_id.to_string();
        let chat_id = chat_id.to_string();
        tokio::spawn(async move {
            agent::run_triage_job(state, session_id, chat_id).await;
        });
    } else if lowered.contains("@agent") && !local_agent {
        let state = state.clone();
        let session_id = session_id.to_string();
        let chat_id = chat_id.to_string();
        tokio::spawn(async move {
            agent::handle_mention(state, session_id, chat_id).await;
        });
    } else if !lowered.contains("@agent") {
        // Plain team chat: the listening agent (if the owner turned it on)
        // decides whether to chime in.
        tokio::spawn(crate::listen::on_team_message(
            state.clone(),
            session_id.to_string(),
            chat_id.to_string(),
            message.text.clone(),
        ));
    }
}

/// Retains the saved content for later blueprint generation, then defers to
/// `trigger_watcher` for the cost-tiered check. This is the legacy
/// whole-file path, kept for a path's first sync before any CRDT buffer
/// exists for it (see `ClientMessage::BufferJoin`/`BufferOp`); once a buffer
/// exists, the client switches to sending `BufferOp` instead, so this and
/// the CRDT path never both overwrite `files` for the same path at once —
/// that double-write would silently reintroduce last-write-wins underneath
/// the CRDT merge. The file content is never broadcast to peers.
/// Only the client's own fixed AI labels are accepted as the sender, so a
/// peer can't use this path to post chat under an arbitrary name. `author`
/// lets the asking client skip the echo of a reply it already shows.
async fn handle_ai_reply(state: &AppState, session_id: &str, user_id: &str, label: String, text: String, chat_id: &str) {
    if !AI_REPLY_LABELS.contains(&label.as_str()) || text.trim().is_empty() {
        return;
    }
    post_chat_in(state, session_id, chat_id, &label, text, Some(user_id.to_string())).await;
}

const AI_REPLY_LABELS: [&str; 3] = ["AI (Ask)", "AI (Plan)", "AI (Agent)"];

#[allow(clippy::too_many_arguments)]
async fn handle_file_save_message(
    state: &AppState,
    session_id: &str,
    user_id: &str,
    connection_id: u64,
    lane: &Lane,
    path: String,
    content: String,
    origin: Option<String>,
    // When the sender sent only what changed: the version it applies to,
    // the version it makes, and the change, passed on to clients that
    // apply patches.
    patch: Option<(String, String, Vec<crate::patch::PatchOp>)>,
) {
    // The agent never saves files itself, but guard against self-triggering
    // the watcher the same way chat does, for consistency.
    if user_id == AGENT_USER_ID {
        return;
    }

    let known_content = state.hub.get_file_in(session_id, lane, &path).await;
    let previous_content = known_content.clone().unwrap_or_default();
    state
        .hub
        .save_file_in(session_id, lane, path.clone(), content.clone())
        .await;
    // Peers decide locally whether to write it (only when they don't already
    // have a different copy), so a share never clobbers someone's work.
    let full = json!({"type": "file_saved", "path": path, "sender": user_id, "origin": origin, "content": content});
    let patched = patch.map(|(base_hash, hash, ops)| {
        json!({
            "type": "file_patched",
            "path": path,
            "sender": user_id,
            "origin": origin,
            "base_hash": base_hash,
            "hash": hash,
            "patch": ops,
        })
    });
    // Teammates on another branch get the change as context: who changed
    // what on which branch, and the new version to compare with, never to
    // write into their own files.
    let elsewhere = json!({
        "type": "branch_file",
        "path": path,
        "sender": user_id,
        "origin": origin,
        "branch": lane.history_key(),
        "previous": known_content,
        "content": content,
    });
    state.hub.broadcast_file_in(session_id, connection_id, lane, &full, patched.as_ref(), &elsewhere).await;
    if let Err(error) = crate::history::record(
        &state.pool,
        session_id,
        &path,
        lane.history_key(),
        &content,
        known_content.as_deref(),
        user_id,
        origin.as_deref(),
    )
    .await
    {
        eprintln!("history: recording {path} for {session_id} failed: {error}");
    }
    // The rest (the session's change list, work lanes and the watching team
    // agent) follows the main lane, which the whole team builds on.
    if *lane != Lane::Main {
        return;
    }
    if let Some(change) = state
        .hub
        .record_file_save(
            session_id,
            &path,
            user_id,
            origin.as_deref(),
            known_content.as_deref(),
            &content,
        )
        .await
    {
        state
            .hub
            .broadcast(session_id, &json!({"type": "file_change", "change": change}))
            .await;
        persist_changes(state, session_id).await;
    }
    check_work_lane(state, session_id, &path, user_id).await;
    trigger_watcher(state, session_id, &path, &previous_content, &content).await;
}

/// Phase 6's work-lane warning: if the blueprint's "## Work Split" section
/// assigns `path` to a participant other than whoever just saved it, warns
/// the session instead of silently letting the edit stand — advisory only,
/// since the CRDT layer already guarantees nothing is lost; this is about
/// surfacing an *ownership* drift, not a data-loss risk. A path the
/// blueprint doesn't mention, or assigns to `agent` or to the saver
/// themself, is not a warning case.
async fn check_work_lane(state: &AppState, session_id: &str, path: &str, user_id: &str) {
    let blueprint = state.hub.get_blueprint(session_id).await;
    let mut owners = agent::parse_work_split(&blueprint);
    // The task board is the more specific assignment, so it wins.
    owners.extend(state.hub.get_tasks(session_id).await.file_owners());
    let Some(owner) = owners.get(path) else {
        return;
    };
    if owner == user_id || owner == AGENT_USER_ID {
        return;
    }
    // The reference names people (it's written from a chat that shows names),
    // so the owner may be the saver's name rather than their id.
    let names = member_display_names(state, session_id).await;
    if names
        .get(user_id)
        .is_some_and(|name| name.eq_ignore_ascii_case(owner.trim()))
    {
        return;
    }
    state.hub.record_lane_warning(session_id).await;
    state
        .hub
        .broadcast(
            session_id,
            &json!({"type": "lane_warning", "path": path, "editor": user_id, "owner": owner}),
        )
        .await;
}

/// Shared by both `handle_file_save_message` (the legacy whole-file path)
/// and the CRDT `BufferOp` path: runs the free gatekeeper check against the
/// post-change text and, only if it matches a blueprint symbol, debounces
/// and spawns the paid watcher call with a diff of what changed.
async fn trigger_watcher(
    state: &AppState,
    session_id: &str,
    path: &str,
    previous_text: &str,
    new_text: &str,
) {
    let blueprint = state.hub.get_blueprint(session_id).await;
    let matched_symbols = agent::matching_blueprint_symbols(&blueprint, new_text);
    if matched_symbols.is_empty() {
        return;
    }

    let diff = agent::diff_content(previous_text, new_text);
    // Rank by the matched symbols themselves rather than recency, so a file
    // that calls `calculate_total` gets surfaced even if nobody's touched it
    // in this session for an hour — the whole point of cross-file awareness
    // is catching exactly that case, which a recency cutoff would miss.
    let other_files = state
        .hub
        .relevant_files(
            session_id,
            &matched_symbols,
            Some(path),
            agent::CROSS_FILE_SCAN_BUDGET_CHARS,
        )
        .await;
    let cross_file = agent::cross_file_context(&other_files, &matched_symbols);
    let generation = state.hub.bump_watcher_generation(session_id, path).await;

    let state = state.clone();
    let session_id = session_id.to_string();
    let path = path.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(WATCHER_DEBOUNCE).await;
        if !state
            .hub
            .is_current_watcher_generation(&session_id, &path, generation)
            .await
        {
            // A newer change to this same path arrived during the debounce
            // window; that change's own task will run the check instead.
            return;
        }
        agent::check_file_save(
            state,
            session_id,
            path,
            diff,
            cross_file,
            blueprint,
            matched_symbols,
        )
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_files_asked_for_are_copied_out() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        for name in ["a.rs", "b.rs", "c.rs"] {
            hub.save_file_in("s1", &Lane::Main, name.to_string(), format!("// {name}")).await;
        }
        hub.save_file_in("s1", &Lane::Branch("feature".into()), "a.rs".to_string(), "// on the branch".to_string()).await;
        let got = hub.some_files_in("s1", &Lane::Main, &["a.rs", "c.rs", "missing.rs"]).await;
        assert_eq!(got.len(), 2);
        assert_eq!(got["a.rs"], "// a.rs");
        assert_eq!(got["c.rs"], "// c.rs");
        // Each lane answers from its own files.
        let branch = hub.some_files_in("s1", &Lane::Branch("feature".into()), &["a.rs", "b.rs"]).await;
        assert_eq!(branch.len(), 1);
        assert_eq!(branch["a.rs"], "// on the branch");
        assert!(hub.some_files_in("nowhere", &Lane::Main, &["a.rs"]).await.is_empty());
    }

    #[tokio::test]
    async fn a_session_holds_only_so_many_shared_files() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        let (most_files, _) = session_ceiling();
        assert_eq!(hub.room_for_file("s1", &Lane::Main, "a.rs", 10).await, Ok(()));
        for index in 0..most_files {
            hub.save_file_in("s1", &Lane::Main, format!("f{index}.txt"), "x".to_string()).await;
        }
        // Full: a new file is turned away, and the sender is told once.
        assert_eq!(hub.room_for_file("s1", &Lane::Main, "new.txt", 10).await, Err(true));
        assert_eq!(hub.room_for_file("s1", &Lane::Main, "other.txt", 10).await, Err(false));
        // A file the session already holds can still change.
        assert_eq!(hub.room_for_file("s1", &Lane::Main, "f0.txt", 10).await, Ok(()));
        // Another branch has its own room.
        assert_eq!(hub.room_for_file("s1", &Lane::Branch("feature".into()), "new.txt", 10).await, Ok(()));
    }

    #[tokio::test]
    async fn presence_tracks_most_recent_open_path() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        assert!(hub.get_presence("s1").await.is_empty());

        hub.set_presence("s1", "alice", "a.rs".to_string()).await;
        hub.set_presence("s1", "alice", "b.rs".to_string()).await;
        assert_eq!(
            hub.get_presence("s1").await.get("alice"),
            Some(&"b.rs".to_string())
        );
    }

    #[tokio::test]
    async fn nobody_stays_on_a_file_that_was_removed() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.add_peer("s1", "bob").await;
        hub.save_file_in("s1", &Lane::Main, "gone.rs".to_string(), "x".to_string()).await;
        hub.set_presence("s1", "alice", "gone.rs".to_string()).await;
        hub.set_presence("s1", "bob", "kept.rs".to_string()).await;
        hub.remove_file_in("s1", &Lane::Main, "gone.rs").await;
        let presence = hub.get_presence("s1").await;
        assert!(presence.get("alice").is_none());
        assert_eq!(presence.get("bob"), Some(&"kept.rs".to_string()));
    }

    #[tokio::test]
    async fn closing_the_file_leaves_nobody_on_it() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.set_presence("s1", "alice", "a.rs".to_string()).await;
        hub.set_presence("s1", "alice", String::new()).await;
        assert!(hub.get_presence("s1").await.get("alice").is_none());
    }

    #[tokio::test]
    async fn remove_peer_keeps_channel_state_for_resume() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.save_file("s1", "a.rs".to_string(), "fn a() {}".to_string())
            .await;
        hub.remove_peer("s1", "alice").await;

        // Phase 7: disconnecting must not drop session state — only a
        // server restart (handled separately, via checkpoint rehydration)
        // should ever reset it.
        assert_eq!(
            hub.get_file("s1", "a.rs").await,
            Some("fn a() {}".to_string())
        );
    }

    #[tokio::test]
    async fn catch_up_digest_is_none_for_a_first_time_join() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.push_chat_message(
            "s1",
            ChatMessage {
                sender: "bob".to_string(),
                text: "hi".to_string(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(hub.catch_up_digest("s1", "alice").await, None);
    }

    #[tokio::test]
    async fn catch_up_digest_reports_messages_missed_since_disconnect() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.remove_peer("s1", "alice").await; // records last_seen_total_messages = 0
        hub.push_chat_message(
            "s1",
            ChatMessage {
                sender: "bob".to_string(),
                text: "fixed the bug".to_string(),
                ..Default::default()
            },
        )
        .await;

        let digest = hub
            .catch_up_digest("s1", "alice")
            .await
            .expect("should have a digest");
        assert!(digest.contains("1 message"));
        assert!(digest.contains("fixed the bug"));

        assert_eq!(
            hub.catch_up_digest("s1", "bob").await,
            None,
            "bob never left, so nothing to catch up on"
        );
    }

    /// Regression test for a real bug caught in review: `catch_up_digest`
    /// used to store a `history` vec *index* at disconnect time, but
    /// `push_chat_message` left-drains `history` once it exceeds
    /// `CHAT_HISTORY_CAP` — so a stored index silently pointed at the wrong
    /// messages after any drain happened while the user was away. This
    /// drives the drain hard enough to prove the counter-based fix doesn't
    /// have the same problem: it must still report the right count and the
    /// right (most recent, still-retained) message text, not garbage.
    #[tokio::test]
    async fn catch_up_digest_survives_history_cap_eviction() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.remove_peer("s1", "alice").await; // last_seen_total_messages = 0

        // Push well past CHAT_HISTORY_CAP (50) while alice is away, forcing
        // `push_chat_message`'s drain to run repeatedly.
        for i in 0..70 {
            hub.push_chat_message(
                "s1",
                ChatMessage { sender: "bob".to_string(), text: format!("message {i}"), ..Default::default() },
            )
            .await;
        }

        let digest = hub.catch_up_digest("s1", "alice").await.expect("should have a digest");
        // The true count (70) must be reported even though only 50 messages
        // physically survived the cap — this is the honest-degradation path
        // documented on `catch_up_digest`, not silent wrong data.
        assert!(digest.contains("70 messages"), "digest was: {digest}");
        // The most recent message must still be the correct tail content,
        // not whatever happened to sit at a stale vec index.
        assert!(digest.contains("message 69"), "digest was: {digest}");
    }

    #[tokio::test]
    async fn relevant_files_ranks_symbol_matches_above_recency() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        // Saved first (so it's the older entry in file_order) but the one
        // whose structural index actually defines `calculate_total`.
        hub.save_file(
            "s1",
            "invoice.rs".to_string(),
            "fn calculate_total() -> u32 { 0 }".to_string(),
        )
        .await;
        // Saved most recently, but unrelated — recency alone would rank it first.
        hub.save_file(
            "s1",
            "unrelated.rs".to_string(),
            "fn unrelated() {}".to_string(),
        )
        .await;

        let results = hub
            .relevant_files("s1", &["calculate_total".to_string()], None, 10_000)
            .await;
        assert_eq!(
            results.first().map(|(path, _)| path.as_str()),
            Some("invoice.rs")
        );
    }

    #[tokio::test]
    async fn rejoining_replays_history_and_gets_a_fresh_replica() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.save_file("s1", "a.rs".to_string(), "hello world".to_string()).await;

        let first = hub.join_buffer("s1", "alice", "a.rs").await.unwrap();
        let mut alice = text::Buffer::new(first.replica_id, text::BufferId::new(1).unwrap(), first.base_text);
        // A deletion leaves a tombstone, which is exactly what a plain-text
        // join used to lose.
        let delete = alice.edit([(0..6, "")]);
        let change = hub
            .apply_buffer_op("s1", "a.rs", "alice", ORIGIN_AGENT, delete)
            .await
            .expect("op should apply")
            .expect("an edit to existing text is a change");
        assert_eq!((change.added, change.removed), (1, 1));
        assert_eq!(change.authors[0].user_id, "alice");
        assert_eq!(change.authors[0].origin, ORIGIN_AGENT);

        let second = hub.join_buffer("s1", "alice", "a.rs").await.unwrap();
        assert_ne!(first.replica_id, second.replica_id);
        let mut rejoined =
            text::Buffer::new(second.replica_id, text::BufferId::new(1).unwrap(), second.base_text);
        rejoined.apply_ops(second.operations.into_iter().map(text::Operation::from));
        assert_eq!(rejoined.text(), "world");
        assert_eq!(rejoined.text(), second.text);
        // The replayed history says who wrote it, and that it was an agent.
        assert_eq!(second.replica_authors, vec![(first.replica_id.as_u16(), "alice".to_string())]);
        assert_eq!(second.agent_edits.len(), 1);

        let append = rejoined.edit([(5..5, "!")]);
        assert!(hub.apply_buffer_op("s1", "a.rs", "bob", ORIGIN_HUMAN, append).await.flatten().is_some());
        assert_eq!(hub.get_file("s1", "a.rs").await.as_deref(), Some("world!"));
        let changes = hub.get_changes("s1").await;
        assert_eq!(changes.len(), 1);
        let authors: Vec<_> = changes[0].authors.iter().map(|author| author.user_id.as_str()).collect();
        assert_eq!(authors, vec!["bob", "alice"]);
    }

    #[tokio::test]
    async fn apply_buffer_op_increments_merge_metric() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub
            .join_buffer("s1", "alice", "a.rs")
            .await
            .expect("join_buffer should succeed");

        assert_eq!(hub.get_metrics("s1").await.merges_applied, 0);

        let buffer_id = text::BufferId::new(1).unwrap();
        let mut buffer = text::Buffer::new(clock::ReplicaId::new(5), buffer_id, String::new());
        let operation = buffer.edit([(0..0, "hello")]);
        hub.apply_buffer_op("s1", "a.rs", "alice", ORIGIN_HUMAN, operation).await;

        assert_eq!(hub.get_metrics("s1").await.merges_applied, 1);
    }

    /// Six people typing into the same file at once, their merges landing
    /// on the server from eight worker threads in whatever order the
    /// scheduler picks: every copy must still end up identical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_editors_on_many_threads_converge() {
        const EDITORS: usize = 6;
        const EDITS_EACH: usize = 40;
        let hub = Hub::new();
        hub.save_file("s1", "shared.py".to_string(), "base\n".to_string()).await;
        hub.add_peer("s1", "owner").await;

        let mut replicas = Vec::new();
        for editor in 0..EDITORS {
            let user = format!("user{editor}");
            hub.add_peer("s1", &user).await;
            let join = hub.join_buffer("s1", &user, "shared.py").await.unwrap();
            let mut buffer = text::Buffer::new(join.replica_id, text::BufferId::new(1).unwrap(), join.base_text);
            buffer.apply_ops(join.operations.into_iter().map(text::Operation::from));
            replicas.push((user, buffer));
        }

        let mut tasks = Vec::new();
        for (user, mut buffer) in replicas {
            let hub = hub.clone();
            tasks.push(tokio::spawn(async move {
                let mut operations = Vec::new();
                for edit in 0..EDITS_EACH {
                    // Alternate between the start and the end so edits from
                    // different people interleave, without ever landing in
                    // the middle of an earlier word (which would make the
                    // text check below meaningless).
                    let offset = if edit % 2 == 0 { 0 } else { buffer.len() };
                    let operation = buffer.edit([(offset..offset, format!("{user}:{edit} "))]);
                    let origin = if edit % 2 == 0 { ORIGIN_AGENT } else { ORIGIN_HUMAN };
                    assert!(
                        hub.apply_buffer_op("s1", "shared.py", &user, origin, operation.clone())
                            .await
                            .is_some()
                    );
                    operations.push(operation);
                    tokio::task::yield_now().await;
                }
                (buffer, operations)
            }));
        }
        let mut finished = Vec::new();
        for task in tasks {
            finished.push(task.await.unwrap());
        }

        let all_operations: Vec<text::Operation> = finished
            .iter()
            .flat_map(|(_, operations)| operations.iter().cloned())
            .collect();
        let server_text = hub.get_file("s1", "shared.py").await.unwrap();
        for (mut buffer, _) in finished {
            // Each editor receives everyone's ops (its own are no-ops).
            buffer.apply_ops(all_operations.iter().rev().cloned());
            assert_eq!(buffer.text(), server_text);
        }
        for editor in 0..EDITORS {
            for edit in 0..EDITS_EACH {
                assert!(server_text.contains(&format!("user{editor}:{edit} ")));
            }
        }
        let change = hub.get_changes("s1").await;
        assert_eq!(change.len(), 1);
        // Everyone shows up as an author, both as themselves and their agent.
        assert_eq!(change[0].authors.len(), EDITORS * 2);
        assert_eq!(hub.get_metrics("s1").await.merges_applied, (EDITORS * EDITS_EACH) as u64);
    }

    #[tokio::test]
    async fn the_first_claim_on_a_file_wins_and_leaving_releases_it() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.add_peer("s1", "bob").await;
        let claim = |path: &str| FileClaim {
            path: path.to_string(),
            holder: "agent panel".to_string(),
            user_id: None,
            symbols: Vec::new(),
        };
        let claims = hub.set_claims("s1", "alice", vec![claim("api.py")]).await;
        assert_eq!(claims.len(), 1);
        // bob can't take api.py while alice's agent holds it.
        let claims = hub.set_claims("s1", "bob", vec![claim("api.py"), claim("ui.tsx")]).await;
        let holders: Vec<(String, String)> = claims
            .iter()
            .map(|claim| (claim.path.clone(), claim.user_id.clone().unwrap()))
            .collect();
        assert_eq!(holders, vec![("api.py".into(), "alice".into()), ("ui.tsx".into(), "bob".into())]);
        hub.remove_peer("s1", "alice").await;
        let claims = hub.get_claims("s1").await;
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].path, "ui.tsx");
    }

    #[tokio::test]
    async fn two_agents_asking_for_the_same_function_at_once_only_one_gets_it() {
        let hub = std::sync::Arc::new(Hub::new());
        hub.add_peer("s1", "alice").await;
        hub.add_peer("s1", "bob").await;
        let claim = |symbols: &[&str]| FileClaim {
            path: "cart.py".to_string(),
            holder: "agent panel".to_string(),
            user_id: None,
            symbols: symbols.iter().map(|symbol| symbol.to_string()).collect(),
        };
        // Both ask at the same moment, many times over: exactly one wins each round.
        for _ in 0..50 {
            hub.set_claims("s1", "alice", Vec::new()).await;
            hub.set_claims("s1", "bob", Vec::new()).await;
            let (a, b) = tokio::join!(
                hub.request_claim("s1", "alice", claim(&["Cart.checkout"])),
                hub.request_claim("s1", "bob", claim(&["Cart.checkout"])),
            );
            assert!(a.is_ok() != b.is_ok(), "exactly one agent gets checkout()");
            let refused = a.err().or(b.err()).unwrap();
            assert_eq!(refused.symbols, vec!["Cart.checkout".to_string()]);
            assert!(refused.user_id.is_some(), "the refusal says whose agent holds it");
        }
        // A different function in the same file is fine; the whole file is not.
        hub.set_claims("s1", "bob", Vec::new()).await;
        hub.set_claims("s1", "alice", Vec::new()).await;
        assert!(hub.request_claim("s1", "alice", claim(&["Cart.checkout"])).await.is_ok());
        assert!(hub.request_claim("s1", "bob", claim(&["Cart.add"])).await.is_ok());
        assert!(hub.request_claim("s1", "bob", claim(&[])).await.is_err());
        // Asking again for what you hold is a yes, and adds to it.
        let claims = hub.request_claim("s1", "alice", claim(&["Cart.total"])).await.unwrap();
        let alice: Vec<&FileClaim> = claims.iter().filter(|c| c.user_id.as_deref() == Some("alice")).collect();
        assert_eq!(alice.len(), 1);
        assert_eq!(alice[0].symbols, vec!["Cart.checkout".to_string(), "Cart.total".to_string()]);
        // Leaving frees it.
        hub.remove_peer("s1", "alice").await;
        assert!(hub.request_claim("s1", "bob", claim(&["Cart.checkout"])).await.is_ok());
    }

    #[tokio::test]
    async fn agents_share_a_file_but_not_a_function() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        hub.add_peer("s1", "bob").await;
        let claim = |symbols: &[&str]| FileClaim {
            path: "store.py".to_string(),
            holder: "I-mode agent".to_string(),
            user_id: None,
            symbols: symbols.iter().map(|symbol| symbol.to_string()).collect(),
        };
        hub.set_claims("s1", "alice", vec![claim(&["TaskStore.complete"])]).await;
        // A different function in the same file: both hold it.
        let claims = hub.set_claims("s1", "bob", vec![claim(&["TaskStore.add"])]).await;
        assert_eq!(claims.len(), 2);
        // The same function, or the whole file, is refused.
        let claims = hub.set_claims("s1", "bob", vec![claim(&["TaskStore.complete"])]).await;
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].user_id.as_deref(), Some("alice"));
        let claims = hub.set_claims("s1", "bob", vec![claim(&[])]).await;
        assert_eq!(claims.len(), 1);

        hub.record_agent_collision("s1").await;
        assert_eq!(hub.get_metrics("s1").await.agent_collisions, 1);
    }

    #[tokio::test]
    async fn seeding_an_empty_shared_buffer_is_not_a_change() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        let join = hub.join_buffer("s1", "alice", "readme.md").await.unwrap();
        let mut alice = text::Buffer::new(join.replica_id, text::BufferId::new(1).unwrap(), join.base_text);
        let seed = alice.edit([(0..0, "# Todo\nA tiny app.\n")]);
        let seeded = hub.apply_buffer_op("s1", "readme.md", "alice", ORIGIN_HUMAN, seed).await;
        assert!(matches!(seeded, Some(None)), "the seed op is applied but isn't a change");

        let length = alice.len();
        let edit = alice.edit([(length..length, "## Team\n")]);
        let change = hub
            .apply_buffer_op("s1", "readme.md", "alice", ORIGIN_HUMAN, edit)
            .await
            .flatten()
            .expect("a real edit is a change");
        assert_eq!((change.added, change.removed), (1, 0));
    }

    /// A session's stored state, as the server writes it while running.
    async fn stored_session() -> AppState {
        let directory = tempfile::tempdir().unwrap().keep();
        let url = format!("sqlite://{}", directory.join("test.db").display());
        let pool = crate::db::init_pool(&url).await.unwrap();
        sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES ('alice', 'a@x', 'h', 'now')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions (id, name, owner_id, created_at) VALUES ('s1', 's', 'alice', 'now')").execute(&pool).await.unwrap();
        crate::test_state(pool)
    }

    #[tokio::test]
    async fn a_session_comes_back_with_every_confirmed_save_after_a_restart() {
        let state = stored_session().await;
        let pool = state.pool.clone();
        // Shared and saved, then the server stops before any checkpoint.
        for (path, branch, content) in
            [("a.rs", "", "one\n"), ("b.rs", "", "kept\n"), ("gone.rs", "", "bye\n"), ("f.rs", "feature", "branch work\n")]
        {
            crate::history::record(&pool, "s1", path, branch, content, None, "alice", Some("share")).await.unwrap();
        }
        crate::history::record(&pool, "s1", "a.rs", "", "two\n", Some("one\n"), "alice", None).await.unwrap();
        crate::history::record_removal(&pool, "s1", "gone.rs", "").await.unwrap();

        // The server is back: the first person to join finds an empty channel.
        state.hub.add_peer("s1", "bob").await;
        rehydrate_session(&state, "s1").await;
        let main = state.hub.files_in("s1", &Lane::Main).await;
        assert_eq!(main.get("a.rs").map(String::as_str), Some("two\n"), "the newest save, not the first");
        assert_eq!(main.get("b.rs").map(String::as_str), Some("kept\n"));
        assert!(!main.contains_key("gone.rs"), "a file removed for everyone stays removed");
        assert!(!main.contains_key("f.rs"), "a branch's file isn't in the main lane");
        let branch = state.hub.files_in("s1", &Lane::Branch("feature".to_string())).await;
        assert_eq!(branch.get("f.rs").map(String::as_str), Some("branch work\n"));

        // Someone joining later changes nothing: live files are never replaced.
        state.hub.save_file("s1", "a.rs".to_string(), "three\n".to_string()).await;
        rehydrate_session(&state, "s1").await;
        assert_eq!(state.hub.files_in("s1", &Lane::Main).await.get("a.rs").map(String::as_str), Some("three\n"));
    }

    #[tokio::test]
    async fn what_was_saved_after_the_last_checkpoint_comes_back_too() {
        let state = stored_session().await;
        let pool = state.pool.clone();
        let before: HashMap<String, String> =
            [("old.rs", "as checkpointed\n"), ("edited.rs", "v1\n"), ("removed.rs", "x\n")].map(|(path, text)| (path.to_string(), text.to_string())).into();
        for (path, content) in &before {
            crate::history::record(&pool, "s1", path, "", content, None, "alice", Some("share")).await.unwrap();
        }
        // The checkpoint was taken two minutes ago...
        crate::checkpoint::write_checkpoint(&state, "s1", &before, "", chrono::Utc::now() - chrono::Duration::seconds(120)).await.unwrap();
        // ...and since then one file changed, one was added, one removed.
        crate::history::record(&pool, "s1", "edited.rs", "", "v2\n", Some("v1\n"), "alice", None).await.unwrap();
        crate::history::record(&pool, "s1", "new.rs", "", "fresh\n", None, "alice", Some("share")).await.unwrap();
        crate::history::record_removal(&pool, "s1", "removed.rs", "").await.unwrap();

        state.hub.add_peer("s1", "bob").await;
        rehydrate_session(&state, "s1").await;
        let main = state.hub.files_in("s1", &Lane::Main).await;
        assert_eq!(main.get("old.rs").map(String::as_str), Some("as checkpointed\n"));
        assert_eq!(main.get("edited.rs").map(String::as_str), Some("v2\n"), "not the checkpoint's older version");
        assert_eq!(main.get("new.rs").map(String::as_str), Some("fresh\n"), "shared after the checkpoint");
        assert!(!main.contains_key("removed.rs"), "removed after the checkpoint");
        assert_eq!(main.len(), 3);
    }

    #[tokio::test]
    async fn restored_changes_fill_an_empty_list_but_never_replace_new_ones() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        let saved = FileChange {
            path: "server/app.js".to_string(),
            added: 16,
            removed: 0,
            authors: vec![ChangeAuthor {
                user_id: "laura".to_string(),
                origin: ORIGIN_AGENT.to_string(),
                last_changed_at: 1,
            }],
        };
        let encoded = serde_json::to_string(&vec![saved]).unwrap();
        let decoded: Vec<FileChange> = serde_json::from_str(&encoded).unwrap();
        hub.restore_changes("s1", decoded.clone()).await;
        assert_eq!(hub.get_changes("s1").await[0].path, "server/app.js");

        hub.record_file_save("s1", "ml/model.py", "bob", Some(ORIGIN_HUMAN), None, "x\n").await;
        hub.restore_changes("s1", decoded).await;
        assert_eq!(hub.get_changes("s1").await.len(), 2, "a restore never drops newer changes");
    }

    #[test]
    fn catch_up_returns_files_by_path_within_the_cap() {
        let files = HashMap::from([
            ("b.py".to_string(), "b".to_string()),
            ("a.py".to_string(), "a".to_string()),
            ("huge.bin".to_string(), "x".repeat(CATCH_UP_MAX_BYTES)),
        ]);
        let (included, truncated) = files_for_catch_up(files);
        let paths: Vec<&str> = included.iter().map(|file| file["path"].as_str().unwrap()).collect();
        assert_eq!(paths, vec!["a.py", "b.py"]);
        assert!(truncated);
    }

    #[tokio::test]
    async fn syncing_a_file_that_was_only_opened_is_a_change() {
        let hub = Hub::new();
        hub.add_peer("s1", "bob").await;
        let join = hub.join_buffer("s1", "bob", "ml/model.py").await.unwrap();
        let mut bob = text::Buffer::new(join.replica_id, text::BufferId::new(1).unwrap(), join.base_text);
        let seed = bob.edit([(0..0, "def predict(m):\n    return 'billing'\n")]);
        hub.apply_buffer_op("s1", "ml/model.py", "bob", ORIGIN_HUMAN, seed).await;

        let change = hub
            .record_file_save("s1", "ml/model.py", "bob", Some(ORIGIN_AGENT), None, &bob.text())
            .await
            .expect("syncing an opened, unedited file still lists it");
        assert_eq!((change.added, change.removed), (2, 0));

        // Once listed, further saves of the live buffer aren't counted twice.
        let again = hub
            .record_file_save("s1", "ml/model.py", "bob", Some(ORIGIN_AGENT), None, &bob.text())
            .await;
        assert!(again.is_none());
    }

    #[tokio::test]
    async fn file_saves_count_changes_but_shares_only_set_the_baseline() {
        let hub = Hub::new();
        hub.add_peer("s1", "alice").await;
        let shared = hub
            .record_file_save("s1", "a.py", "alice", Some("share"), None, "a\nb\n")
            .await;
        assert!(shared.is_none());
        let change = hub
            .record_file_save("s1", "a.py", "bob", Some(ORIGIN_AGENT), Some("a\nb\n"), "a\nc\nd\n")
            .await
            .expect("an edit after the share is a change");
        assert_eq!((change.added, change.removed), (2, 1));
        let created = hub
            .record_file_save("s1", "new.py", "bob", Some(ORIGIN_AGENT), None, "x\ny\n")
            .await
            .expect("a new file is a change");
        assert_eq!((created.added, created.removed), (2, 0));
        assert_eq!(created.authors[0].origin, ORIGIN_AGENT);
    }

    #[test]
    fn line_change_counts_counts_whole_lines() {
        assert_eq!(line_change_counts("", ""), (0, 0));
        assert_eq!(line_change_counts("a\n", "a\nb\n"), (1, 0));
        assert_eq!(line_change_counts("a\nb\n", "a\n"), (0, 1));
    }

    #[tokio::test]
    async fn evict_idle_sessions_only_removes_empty_and_expired() {
        let hub = Hub::new();

        hub.add_peer("idle", "alice").await;
        hub.save_file("idle", "a.rs".to_string(), "fn a() {}".to_string()).await;
        hub.remove_peer("idle", "alice").await; // zero peers, will be "idle" long enough

        hub.add_peer("occupied", "bob").await; // zero-idle-time, but still has a peer

        // An idle threshold of zero means "idle for any amount of time
        // counts" — lets the test not need a real sleep.
        let evicted = hub.evict_idle_sessions(Duration::from_secs(0)).await;

        assert_eq!(evicted, vec!["idle".to_string()]);
        assert_eq!(hub.get_file("idle", "a.rs").await, None, "the whole channel, including its files, must be gone");
        assert_eq!(
            hub.peer_ids("occupied").await,
            vec!["bob".to_string()],
            "a session with a connected peer must never be evicted"
        );
    }

    #[tokio::test]
    async fn evict_idle_sessions_respects_the_ttl() {
        let hub = Hub::new();
        hub.add_peer("fresh", "alice").await;
        hub.save_file("fresh", "a.rs".to_string(), "fn a() {}".to_string()).await;
        hub.remove_peer("fresh", "alice").await;

        // A long TTL means "not idle long enough yet" — must survive.
        let evicted = hub.evict_idle_sessions(Duration::from_secs(3600)).await;
        assert!(evicted.is_empty());
        assert_eq!(
            hub.get_file("fresh", "a.rs").await,
            Some("fn a() {}".to_string()),
            "channel and its files must still be there — not evicted yet"
        );
    }
}

/// Turns the user ids at the start of catch-up digest lines ("[<id>] …",
/// "[<id>'s AI] …") into names, so a returning person reads "Alice", not an id.
fn name_catch_up_lines(digest: &str, name: &dyn Fn(&str) -> String) -> String {
    digest
        .lines()
        .map(|line| {
            let Some(rest) = line.strip_prefix('[') else {
                return line.to_string();
            };
            let Some((who, text)) = rest.split_once("] ") else {
                return line.to_string();
            };
            let who = match who.strip_suffix("'s AI") {
                Some(id) => format!("{}'s AI", name(id)),
                None => name(who),
            };
            format!("{who}: {text}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod catch_up_name_tests {
    use super::name_catch_up_lines;

    #[test]
    fn ids_in_the_away_summary_become_names() {
        let names = |id: &str| match id {
            "a1" => "Alice".to_string(),
            "b2" => "Bob".to_string(),
            other => other.to_string(),
        };
        let digest = "2 messages while you were away:\n[a1] hi\n[a1's AI] Done: added it\n[b2] ok";
        assert_eq!(
            name_catch_up_lines(digest, &names),
            "2 messages while you were away:\nAlice: hi\nAlice's AI: Done: added it\nBob: ok"
        );
    }
}
