//! Tasks that come in from outside the app: a mention of I's bot in Slack,
//! or a Jira comment that starts with "/i". The writer is matched to their I
//! account by email, and the task goes to their own computer the way one
//! from their phone does: Ask, Plan or Cloud, none of which runs commands
//! there. What their AI answers is written back where they asked.
//!
//! One Slack workspace and one Jira site, set in the environment:
//! `SLACK_BOT_TOKEN` and `SLACK_SIGNING_SECRET`; `JIRA_SITE`, `JIRA_EMAIL`,
//! and `JIRA_API_TOKEN`.

use crate::AppState;
use crate::ws::AgentRun;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How far Slack's clock and ours may differ, and how old a request may be:
/// an older one is somebody replaying it.
const SLACK_REQUEST_AGE_SECONDS: i64 = 300;
/// A run can take hours; after this an ask is forgotten.
const WAITS_AT_MOST: Duration = Duration::from_secs(5 * 60 * 60);
const MAX_WAITING_EACH: usize = 5;
const MAX_TASK_CHARS: usize = 4_000;
const MAX_ABOUT_CHARS: usize = 2_500;
const MAX_REPLY_CHARS: usize = 3_500;
const TAKEN_REMEMBERED: usize = 500;
const EMAIL_KEPT_FOR: Duration = Duration::from_secs(60 * 60);
/// As much of a task as it takes to know its run by.
const KNOWN_BY_CHARS: usize = 60;
/// A task's name on the way to the computer and back starts with this.
const ASK_ID_PREFIX: &str = "o";
/// How every comment this server writes on a Jira issue starts. No task
/// starts this way, so the server never takes its own words for one.
const JIRA_REPLY_MARK: &str = "[I]";
/// What a computer can say about a task it was handed.
pub const ASK_STATES: &[&str] = &["started", "refused", "done", "failed"];

const HOW_TO: &str = "Tell me what to do. Start with \"ask:\" for a question about the code or \"plan:\" for a plan; \
                      anything else is built and tested on a cloud machine.";
const NO_EMAIL: &str = "I can't see your email here, so I can't tell which I account is yours.";
const NO_ACCOUNT: &str = "No I account uses your email here. Sign in to I with that email, then ask again.";
const NO_COMPUTER: &str = "Your computer isn't in a session right now. Open I there, join your session, then ask again.";
const TOO_MANY: &str = "You have a few tasks going already. Ask again when one is done.";
const NOT_STARTED: &str = "Your computer got this but didn't start it. In I, open the session menu and choose Open on phone \
                           to let tasks in for 12 hours, then ask again.";

#[derive(Clone, Default)]
pub struct Outside {
    slack: Option<Arc<Slack>>,
    jira: Option<Arc<Jira>>,
    inner: Arc<Mutex<Inner>>,
}

struct Slack {
    bot_token: String,
    signing_secret: String,
    api: String,
}

struct Jira {
    site: String,
    email: String,
    api_token: String,

}

#[derive(Default)]
struct Inner {
    waiting: Vec<Waiting>,
    next_id: u64,
    /// Events already taken: Slack and Jira both send one again when the
    /// answer to it was slow.
    taken: VecDeque<String>,
    slack_emails: HashMap<String, (Option<String>, Instant)>,
    /// The workspace the bot token belongs to, and the bot's own user there.
    slack_self: Option<(String, String)>,
    /// The account this server's Jira key belongs to.
    jira_self: Option<String>,
    /// When Jira was last asked whether a comment is real: a brake on
    /// strangers making this server ask it over and over.
    jira_asked: VecDeque<Instant>,
}

/// Where a task was asked, and so where its answer goes.
#[derive(Clone, Debug, PartialEq)]
enum Place {
    Slack { channel: String, thread: String },
    Jira { issue: String },
}

/// A task handed to someone's computer whose answer hasn't been written
/// back yet.
struct Waiting {
    id: u64,
    user_id: String,
    session_id: String,
    mode: &'static str,
    /// The start of the task: its run is known by having it in its goal.
    known_by: String,
    place: Place,
    /// Whether the computer has said, one way or the other, that it began.
    started: bool,
    run_id: Option<String>,
    asked: Instant,
    asked_at: chrono::DateTime<chrono::Utc>,
}

/// What a run's news means for the place its task was asked.
#[derive(Debug, PartialEq)]
enum News {
    Started { session_id: String, mode: &'static str },
    Refused,
    Finished,
}

impl Outside {
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
        let slack = (|| {
            Some(Arc::new(Slack {
                bot_token: var("SLACK_BOT_TOKEN")?,
                signing_secret: var("SLACK_SIGNING_SECRET")?,
                api: var("SLACK_API_URL").unwrap_or_else(|| "https://slack.com/api".to_string()).trim_end_matches('/').to_string(),
            }))
        })();
        let jira = (|| {
            Some(Arc::new(Jira {
                site: jira_site(&var("JIRA_SITE")?)?,
                email: var("JIRA_EMAIL")?,
                api_token: var("JIRA_API_TOKEN")?,
            }))
        })();
        Self { slack, jira, inner: Default::default() }
    }

    pub fn describe(&self) -> String {
        let set = |on: bool| if on { "configured" } else { "not configured" };
        format!("slack: {}; jira: {}", set(self.slack.is_some()), set(self.jira.is_some()))
    }

    /// Whether this event is new; a repeat of one already taken isn't.
    fn first_time(&self, event: String) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.taken.contains(&event) {
            return false;
        }
        inner.taken.push_back(event);
        while inner.taken.len() > TAKEN_REMEMBERED {
            inner.taken.pop_front();
        }
        true
    }

    /// Whether Jira may be asked about one more comment this minute.
    fn may_ask_jira(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        while inner.jira_asked.front().is_some_and(|at| at.elapsed() > Duration::from_secs(60)) {
            inner.jira_asked.pop_front();
        }
        if inner.jira_asked.len() >= JIRA_CHECKS_A_MINUTE {
            return false;
        }
        inner.jira_asked.push_back(Instant::now());
        true
    }

    fn waiting_for(&self, user_id: &str) -> usize {
        self.inner.lock().map(|inner| inner.waiting.iter().filter(|waiting| waiting.user_id == user_id).count()).unwrap_or(0)
    }

    fn wait_for(&self, user_id: &str, session_id: &str, mode: &'static str, task: &str, place: Place) -> u64 {
        let Ok(mut inner) = self.inner.lock() else {
            return 0;
        };
        inner.waiting.retain(|waiting| waiting.asked.elapsed() < WAITS_AT_MOST);
        inner.next_id += 1;
        let id = inner.next_id;
        inner.waiting.push(Waiting {
            id,
            user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            mode,
            known_by: known_by(task),
            place,
            started: false,
            run_id: None,
            asked: Instant::now(),
            asked_at: chrono::Utc::now(),
        });
        id
    }

    /// Lets go of a task its computer never began, giving back where it
    /// was asked.
    fn give_up_unstarted(&self, id: u64) -> Option<Place> {
        let mut inner = self.inner.lock().ok()?;
        let index = inner.waiting.iter().position(|waiting| waiting.id == id && !waiting.started)?;
        Some(inner.waiting.remove(index).place)
    }

    /// Forgets a task that was never handed over.
    fn forget(&self, id: u64) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.waiting.retain(|waiting| waiting.id != id);
        }
    }

    /// Ties what a computer says about a task ("started", "refused", "done",
    /// "failed") to the task, which has to be that person's own. `None` when
    /// there's no such task, or nothing new to say about it.
    fn match_update(&self, session_id: &str, user_id: &str, ask_id: &str, said: &str) -> Option<(Place, News)> {
        let id = ask_id.strip_prefix(ASK_ID_PREFIX)?.parse::<u64>().ok()?;
        let mut inner = self.inner.lock().ok()?;
        let index = inner.waiting.iter().position(|waiting| waiting.id == id && waiting.user_id == user_id && waiting.session_id == session_id)?;
        match said {
            "started" => {
                let waiting = &mut inner.waiting[index];
                if waiting.started {
                    return None;
                }
                waiting.started = true;
                Some((waiting.place.clone(), News::Started { session_id: waiting.session_id.clone(), mode: waiting.mode }))
            }
            "refused" => Some((inner.waiting.remove(index).place, News::Refused)),
            _ => Some((inner.waiting.remove(index).place, News::Finished)),
        }
    }

    /// Whether this is the name of a task from Slack or Jira that is still
    /// waiting (one from a phone isn't: its answer goes to the phone).
    fn knows(&self, ask_id: &str) -> bool {
        let Some(id) = ask_id.strip_prefix(ASK_ID_PREFIX).and_then(|id| id.parse::<u64>().ok()) else {
            return false;
        };
        self.inner.lock().is_ok_and(|inner| inner.waiting.iter().any(|waiting| waiting.id == id))
    }

    /// Ties a run's news to the task it was started for, if there is one.
    fn match_run(&self, session_id: &str, run: &AgentRun) -> Option<(Place, News)> {
        let mut inner = self.inner.lock().ok()?;
        let started_at = chrono::DateTime::parse_from_rfc3339(&run.started_at).ok().map(|at| at.with_timezone(&chrono::Utc));
        let index = inner
            .waiting
            .iter()
            .position(|waiting| waiting.user_id == run.user_id && waiting.session_id == session_id && waiting.run_id.as_deref() == Some(&run.run_id))
            .or_else(|| {
                inner.waiting.iter().position(|waiting| {
                    waiting.run_id.is_none()
                        && waiting.user_id == run.user_id
                        && waiting.session_id == session_id
                        && run.goal.contains(&waiting.known_by)
                        // (A run from before the ask isn't its answer.)
                        && started_at.is_none_or(|at| at + chrono::Duration::seconds(2) >= waiting.asked_at)
                })
            })?;
        if run.status != "running" {
            return Some((inner.waiting.remove(index).place, News::Finished));
        }
        let waiting = &mut inner.waiting[index];
        waiting.run_id = Some(run.run_id.clone());
        // (The computer may have said so itself already.)
        if waiting.started {
            return None;
        }
        waiting.started = true;
        Some((waiting.place.clone(), News::Started { session_id: waiting.session_id.clone(), mode: waiting.mode }))
    }
}

/// The site's address as its API is called: "yourteam.atlassian.net" is
/// taken as https, and only this computer itself is ever called without it.
fn jira_site(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('/');
    let site = if value.contains("://") { value.to_string() } else { format!("https://{value}") };
    let local = site.starts_with("http://127.0.0.1") || site.starts_with("http://localhost");
    if !site.starts_with("https://") && !local {
        eprintln!("jira: JIRA_SITE has to be an https address");
        return None;
    }
    Some(site)
}

fn known_by(task: &str) -> String {
    task.lines().next().unwrap_or_default().trim().chars().take(KNOWN_BY_CHARS).collect()
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "ask" => "Ask",
        "plan" => "Plan",
        _ => "Cloud",
    }
}

/// The way of working a task names at its start ("ask: ...", "plan: ..."),
/// and the task without it. A task that names none goes to a cloud machine.
fn mode_and_task(text: &str) -> (&'static str, String) {
    let text = text.trim();
    for mode in ["ask", "plan", "cloud"] {
        if let Some(head) = text.get(..mode.len())
            && head.eq_ignore_ascii_case(mode)
            && let Some(rest) = text[mode.len()..].trim_start().strip_prefix(':')
        {
            return (mode, rest.trim().chars().take(MAX_TASK_CHARS).collect());
        }
    }
    ("cloud", text.chars().take(MAX_TASK_CHARS).collect())
}

/// Finds the writer's account and their computer, hands the task over, and
/// says so (or why not) where it was asked.
async fn take_task(state: &AppState, place: Place, from: &str, email: Option<String>, text: String) {
    let (mode, task) = mode_and_task(&text);
    if task.is_empty() {
        return reply(state, &place, HOW_TO).await;
    }
    let Some(email) = email.map(|email| email.trim().to_string()).filter(|email| !email.is_empty()) else {
        return reply(state, &place, NO_EMAIL).await;
    };
    let user: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE lower(email) = lower(?)").bind(&email).fetch_optional(&state.pool).await.ok().flatten();
    let Some((user_id,)) = user else {
        return reply(state, &place, NO_ACCOUNT).await;
    };
    if state.outside.waiting_for(&user_id) >= MAX_WAITING_EACH {
        return reply(state, &place, TOO_MANY).await;
    }
    let task = crate::guard::clean_chat(&task);
    let mut handed_over = None;
    for session_id in state.hub.workplace_sessions(&user_id).await {
        // (Waited for before it is sent: a computer can answer at once.)
        let id = state.outside.wait_for(&user_id, &session_id, mode, &task, place.clone());
        let message = json!({"type": "remote_ask", "text": task, "mode": mode, "from": from, "ask_id": format!("{ASK_ID_PREFIX}{id}")});
        if state.hub.send_to_workplaces(&session_id, &user_id, &message).await {
            handed_over = Some(id);
            break;
        }
        state.outside.forget(id);
    }
    let Some(id) = handed_over else {
        return reply(state, &place, NO_COMPUTER).await;
    };
    // A computer that doesn't start it says nothing: say so here rather
    // than leave the ask hanging.
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(not_started_after()).await;
        if let Some(place) = state.outside.give_up_unstarted(id) {
            reply(&state, &place, NOT_STARTED).await;
        }
    });
}

fn not_started_after() -> Duration {
    let seconds = std::env::var("OUTSIDE_NOT_STARTED_SECONDS").ok().and_then(|value| value.trim().parse::<u64>().ok()).unwrap_or(60);
    Duration::from_secs(seconds.clamp(1, 600))
}

/// Called for every run update a computer sends: when the run is the
/// answer to a task from outside, its start and its end are written back.
pub async fn note_run(state: &AppState, session_id: &str, run: &AgentRun) {
    let Some((place, news)) = state.outside.match_run(session_id, run) else {
        return;
    };
    let text = match news {
        News::Started { session_id, mode } => started_text(state, &session_id, mode).await,
        News::Refused => NOT_STARTED.to_string(),
        News::Finished => result_text(&run.status, run.summary.as_deref(), &run.files),
    };
    reply(state, &place, &text).await;
}

/// Called when a computer says itself how a task it was handed is going.
/// That reaches only the place the task was asked, whatever its person
/// shares with the team. `false` when the task isn't one from Slack or Jira.
pub async fn take_update(state: &AppState, session_id: &str, user_id: &str, ask_id: &str, said: &str, text: Option<&str>, files: &[String]) -> bool {
    if !state.outside.knows(ask_id) {
        return false;
    }
    if let Some((place, news)) = state.outside.match_update(session_id, user_id, ask_id, said) {
        let text = match news {
            News::Started { session_id, mode } => started_text(state, &session_id, mode).await,
            News::Refused => NOT_STARTED.to_string(),
            News::Finished => result_text(said, text, files),
        };
        reply(state, &place, &text).await;
    }
    true
}

async fn started_text(state: &AppState, session_id: &str, mode: &str) -> String {
    let name: Option<(String,)> =
        sqlx::query_as("SELECT name FROM sessions WHERE id = ?").bind(session_id).fetch_optional(&state.pool).await.ok().flatten();
    match name {
        Some((name,)) => format!("Working on it in {name} ({}).", mode_label(mode)),
        None => format!("Working on it ({}).", mode_label(mode)),
    }
}

/// How a task ended, in words: what the AI answered and what it changed.
fn result_text(status: &str, answer: Option<&str>, files: &[String]) -> String {
    let answer = answer.map(str::trim).filter(|answer| !answer.is_empty());
    let mut text = match (status, answer) {
        ("done", Some(answer)) => answer.to_string(),
        ("done", None) => "Done.".to_string(),
        ("stopped", _) => "Stopped on your computer.".to_string(),
        (_, Some(answer)) => format!("It didn't finish: {answer}"),
        (_, None) => "It didn't finish: something went wrong on your computer.".to_string(),
    };
    if !files.is_empty() {
        let shown: Vec<&str> = files.iter().take(8).map(String::as_str).collect();
        text.push_str(&format!("\n\nChanged: {}", shown.join(", ")));
        if files.len() > shown.len() {
            text.push_str(&format!(" and {} more", files.len() - shown.len()));
        }
    }
    text
}

async fn reply(state: &AppState, place: &Place, text: &str) {
    let text: String = crate::guard::redact_secrets(text).chars().take(MAX_REPLY_CHARS).collect();
    match place {
        Place::Slack { channel, thread } => {
            if let Some(slack) = &state.outside.slack {
                let message = json!({"channel": channel, "thread_ts": thread, "text": for_slack(&text), "unfurl_links": false});
                slack_post(state, slack, "chat.postMessage", message).await;
            }
        }
        Place::Jira { issue } => {
            if let Some(jira) = &state.outside.jira {
                // Marked as I's own words: they are posted with a person's
                // key, so without the mark they would read as that person's.
                let body = format!("{JIRA_REPLY_MARK} {}", for_jira(&text));
                jira_post(state, jira, &format!("/rest/api/2/issue/{issue}/comment"), json!({"body": body})).await;
            }
        }
    }
}

/// An AI's Markdown as Slack shows it. What Slack would read as a mention
/// or a link ("<!channel>") is written out as plain characters, so an
/// answer can't call the whole channel.
fn for_slack(markdown: &str) -> String {
    let escaped = markdown.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    plainer(&escaped, "`", "`", "• ")
}

/// An AI's Markdown as a Jira comment shows it.
fn for_jira(markdown: &str) -> String {
    plainer(markdown, "{{", "}}", "- ")
}

fn plainer(markdown: &str, code_open: &str, code_close: &str, bullet: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    for line in markdown.lines() {
        let indent = line.len() - line.trim_start().len();
        let rest = line.trim_start();
        let (lead, rest) = if let Some(item) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
            (bullet, item)
        } else {
            ("", rest)
        };
        // A heading is a line in bold.
        let heading = rest.trim_start_matches('#');
        let rest = if heading.len() < rest.len() && heading.starts_with(' ') { format!("*{}*", heading.trim()) } else { rest.to_string() };
        let mut in_code = false;
        let mut line_out = String::new();
        for (index, part) in rest.split('`').enumerate() {
            if index > 0 {
                line_out.push_str(if in_code { code_close } else { code_open });
                in_code = !in_code;
            }
            if in_code { line_out.push_str(part) } else { line_out.push_str(&part.replace("**", "*")) }
        }
        out.push_str(&line[..indent]);
        out.push_str(lead);
        out.push_str(&line_out);
        out.push('\n');
    }
    out.trim_end().to_string()
}

// ---- Slack ----

/// Whether `signature` (Slack's `X-Slack-Signature`, "v0=<hex>") is this
/// body and time signed with the app's signing secret, and the time is now.
fn slack_signature_is_valid(secret: &str, timestamp: &str, body: &[u8], signature: &str, now: i64) -> bool {
    let Ok(sent) = timestamp.parse::<i64>() else {
        return false;
    };
    if (now - sent).abs() > SLACK_REQUEST_AGE_SECONDS {
        return false;
    }
    let Some(expected) = signature.strip_prefix("v0=").and_then(decode_hex) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(format!("v0:{timestamp}:").as_bytes());
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok()).collect()
}

/// `POST /hooks/slack`: Slack's Events API.
pub async fn slack_events(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(slack) = state.outside.slack.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Slack isn't set up on this server.").into_response();
    };
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default();
    let now = chrono::Utc::now().timestamp();
    if !slack_signature_is_valid(&slack.signing_secret, header("x-slack-request-timestamp"), &body, header("x-slack-signature"), now) {
        return (StatusCode::UNAUTHORIZED, "Bad signature.").into_response();
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "Unexpected payload.").into_response();
    };
    match event["type"].as_str() {
        // Slack checks the address is ours by asking for this back.
        Some("url_verification") => (StatusCode::OK, event["challenge"].as_str().unwrap_or_default().to_string()).into_response(),
        Some("event_callback") => {
            // Slack wants its answer within three seconds: the work goes on after it.
            tokio::spawn(async move { take_slack_event(state, slack, event).await });
            StatusCode::OK.into_response()
        }
        _ => StatusCode::OK.into_response(),
    }
}

async fn take_slack_event(state: AppState, slack: Arc<Slack>, event: Value) {
    let mention = &event["event"];
    // (A bot's own words are never a task: no loops.)
    if mention["type"].as_str() != Some("app_mention") || mention["bot_id"].is_string() {
        return;
    }
    let (Some(user), Some(channel), Some(ts)) = (mention["user"].as_str(), mention["channel"].as_str(), mention["ts"].as_str()) else {
        return;
    };
    let event_id = event["event_id"].as_str().map_or_else(|| format!("slack:{channel}:{ts}"), |id| format!("slack:{id}"));
    if !state.outside.first_time(event_id) {
        return;
    }
    // Only the workspace this server's bot lives in.
    let Some((team, bot)) = slack_self(&state, &slack).await else {
        return;
    };
    if event["team_id"].as_str() != Some(team.as_str()) {
        return;
    }
    let place = Place::Slack { channel: channel.to_string(), thread: mention["thread_ts"].as_str().unwrap_or(ts).to_string() };
    let text = slack_plain_text(mention["text"].as_str().unwrap_or_default(), &bot);
    let email = slack_email(&state, &slack, user).await;
    take_task(&state, place, "slack", email, text).await;
}

/// A Slack message as the person typed it: without the bot's name, with
/// people, channels and links written out, and Slack's escapes undone.
fn slack_plain_text(text: &str, bot: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            // (Not one of Slack's marks: it stays as typed.)
            rest = &rest[open..];
            break;
        };
        let token = &rest[open + 1..open + close];
        let (target, label) = token.split_once('|').map_or((token, None), |(target, label)| (target, Some(label)));
        if let Some(user) = target.strip_prefix('@') {
            if user != bot {
                out.push('@');
                out.push_str(label.unwrap_or(user));
            }
        } else if let Some(channel) = target.strip_prefix('#') {
            out.push('#');
            out.push_str(label.unwrap_or(channel));
        } else if !target.starts_with('!') {
            // A link: the address itself. ("!here" and the like are nothing
            // for an AI.)
            out.push_str(target);
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").trim().to_string()
}

async fn slack_self(state: &AppState, slack: &Slack) -> Option<(String, String)> {
    if let Some(known) = state.outside.inner.lock().ok()?.slack_self.clone() {
        return Some(known);
    }
    let answer = slack_post(state, slack, "auth.test", json!({})).await?;
    let known = (answer["team_id"].as_str()?.to_string(), answer["user_id"].as_str().unwrap_or_default().to_string());
    state.outside.inner.lock().ok()?.slack_self = Some(known.clone());
    Some(known)
}

async fn slack_email(state: &AppState, slack: &Slack, user: &str) -> Option<String> {
    if let Some((email, at)) = state.outside.inner.lock().ok()?.slack_emails.get(user).cloned()
        && at.elapsed() < EMAIL_KEPT_FOR
    {
        return email;
    }
    let answer = slack_get(state, slack, "users.info", &[("user", user)]).await?;
    let person = &answer["user"];
    let email = if person["is_bot"].as_bool() == Some(true) { None } else { person["profile"]["email"].as_str().map(str::to_string) };
    if let Ok(mut inner) = state.outside.inner.lock() {
        inner.slack_emails.insert(user.to_string(), (email.clone(), Instant::now()));
    }
    email
}

async fn slack_post(state: &AppState, slack: &Slack, method: &str, body: Value) -> Option<Value> {
    let sent = state.http_client.post(format!("{}/{method}", slack.api)).bearer_auth(&slack.bot_token).json(&body).send().await;
    slack_answer(method, sent).await
}

async fn slack_get(state: &AppState, slack: &Slack, method: &str, query: &[(&str, &str)]) -> Option<Value> {
    let sent = state.http_client.get(format!("{}/{method}", slack.api)).bearer_auth(&slack.bot_token).query(query).send().await;
    slack_answer(method, sent).await
}

async fn slack_answer(method: &str, sent: Result<reqwest::Response, reqwest::Error>) -> Option<Value> {
    let answer: Value = match sent {
        Ok(response) => response.json().await.ok()?,
        Err(error) => {
            eprintln!("slack: {method} didn't get through: {}", error.without_url());
            return None;
        }
    };
    if answer["ok"].as_bool() != Some(true) {
        eprintln!("slack: {method} was refused: {}", answer["error"].as_str().unwrap_or("no reason given"));
        return None;
    }
    Some(answer)
}

// ---- Jira ----

/// The most times a minute Jira is asked whether a comment is real.
const JIRA_CHECKS_A_MINUTE: usize = 40;

/// `POST /hooks/jira` (and `/hooks/jira/<anything>`, as first set up): a
/// Jira webhook for "comment created". Jira doesn't sign what it sends, so
/// nothing it sends is believed: it only says which comment to look at, and
/// the comment itself is read from the Jira site with this server's own
/// key. A made-up call can't put words in anyone's mouth.
pub async fn jira_webhook(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(jira) = state.outside.jira.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Jira isn't set up on this server.").into_response();
    };
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "Unexpected payload.").into_response();
    };
    if event["webhookEvent"].as_str() == Some("comment_created") {
        tokio::spawn(async move { take_jira_comment(state, jira, event).await });
    }
    StatusCode::OK.into_response()
}

/// A comment's number as Jira gives it: digits, and not many.
fn is_comment_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit())
}

async fn take_jira_comment(state: AppState, jira: Arc<Jira>, event: Value) {
    let Some(issue) = event["issue"]["key"].as_str().filter(|key| is_issue_key(key)).map(str::to_string) else {
        return;
    };
    let Some(id) = event["comment"]["id"].as_str().filter(|id| is_comment_id(id)).map(str::to_string) else {
        return;
    };
    // (Checked on what was sent first, so a comment that isn't for I costs
    // Jira nothing. What is acted on is read from Jira below.)
    if jira_task(&jira_text(&event["comment"]["body"])).is_none() {
        return;
    }
    if !state.outside.first_time(format!("jira:{issue}:{id}")) || !state.outside.may_ask_jira() {
        return;
    }
    // The comment as the Jira site has it. One that isn't there was made up.
    let Some(comment) = jira_get(&state, &jira, &format!("/rest/api/2/issue/{issue}/comment/{id}"), &[]).await else {
        return;
    };
    // (This server's own comments are never a task, so it can't answer
    // itself: each starts with a mark no task starts with. Who wrote a
    // comment doesn't tell them apart: on a small team the key this server
    // writes with is often the very person asking.)
    let Some(task) = jira_task(&jira_text(&comment["body"])) else {
        return;
    };
    let author = &comment["author"];
    let account = author["accountId"].as_str().unwrap_or_default();
    let email = match author["emailAddress"].as_str().filter(|email| !email.is_empty()) {
        Some(email) => Some(email.to_string()),
        None if account.is_empty() => None,
        // Jira often hides emails, but the key's own owner is known.
        None if jira_self(&state, &jira).await.as_deref() == Some(account) => Some(jira.email.clone()),
        None => jira_get(&state, &jira, "/rest/api/2/user", &[("accountId", account)])
            .await
            .and_then(|user| user["emailAddress"].as_str().map(str::to_string)),
    };
    // What the issue is about goes with the task.
    let fields = jira_get(&state, &jira, &format!("/rest/api/2/issue/{issue}"), &[("fields", "summary,description")])
        .await
        .map(|found| found["fields"].clone())
        .unwrap_or_default();
    let summary = fields["summary"].as_str().unwrap_or_default().trim();
    let description: String = jira_text(&fields["description"]).trim().chars().take(MAX_ABOUT_CHARS).collect();
    let mut text = task;
    if !text.is_empty() {
        text.push_str(&format!("\n\nThis was asked on Jira issue {issue}: {summary}"));
        if !description.is_empty() {
            text.push_str(&format!("\n{description}"));
        }
    }
    take_task(&state, Place::Jira { issue }, "jira", email, text).await;
}

async fn jira_self(state: &AppState, jira: &Jira) -> Option<String> {
    if let Some(known) = state.outside.inner.lock().ok()?.jira_self.clone() {
        return Some(known);
    }
    let me = jira_get(state, jira, "/rest/api/2/myself", &[]).await?;
    let account = me["accountId"].as_str()?.to_string();
    state.outside.inner.lock().ok()?.jira_self = Some(account.clone());
    Some(account)
}

/// The task in a comment written for I ("I: fix the tests", "/i fix the
/// tests", "@I plan: ..."), or `None` for a comment that is just a comment.
/// ("I:" is the one to type in Jira itself, where "/" and "@" open menus.)
fn jira_task(body: &str) -> Option<String> {
    let body = body.trim();
    let head = body.get(..2)?;
    if head.eq_ignore_ascii_case("i:") {
        return Some(body[2..].trim().to_string());
    }
    if !head.eq_ignore_ascii_case("/i") && !head.eq_ignore_ascii_case("@i") {
        return None;
    }
    let rest = &body[2..];
    match rest.chars().next() {
        None => Some(String::new()),
        Some(next) if next.is_whitespace() || next == ':' || next == ',' => Some(rest[next.len_utf8()..].trim().to_string()),
        Some(_) => None,
    }
}

/// Jira writes text either plainly or as a tree of marks and words: this
/// is the words either way.
fn jira_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(node) => {
            let mut text = node.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
            if let Some(children) = node.get("content").and_then(Value::as_array) {
                for child in children {
                    text.push_str(&jira_text(child));
                }
            }
            if matches!(node.get("type").and_then(Value::as_str), Some("paragraph" | "heading" | "listItem" | "codeBlock")) {
                text.push('\n');
            }
            text
        }
        _ => String::new(),
    }
}

/// "SHOP-12": letters, digits and "_", a dash, a number.
fn is_issue_key(key: &str) -> bool {
    let Some((project, number)) = key.split_once('-') else {
        return false;
    };
    project.len() <= 20
        && number.len() <= 12
        && project.chars().next().is_some_and(|first| first.is_ascii_alphabetic())
        && project.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

async fn jira_get(state: &AppState, jira: &Jira, path: &str, query: &[(&str, &str)]) -> Option<Value> {
    let sent = state.http_client.get(format!("{}{path}", jira.site)).basic_auth(&jira.email, Some(&jira.api_token)).query(query).send().await;
    jira_answer(path, sent).await
}

async fn jira_post(state: &AppState, jira: &Jira, path: &str, body: Value) -> Option<Value> {
    let sent = state.http_client.post(format!("{}{path}", jira.site)).basic_auth(&jira.email, Some(&jira.api_token)).json(&body).send().await;
    jira_answer(path, sent).await
}

async fn jira_answer(path: &str, sent: Result<reqwest::Response, reqwest::Error>) -> Option<Value> {
    match sent {
        Ok(response) if response.status().is_success() => response.json().await.ok(),
        Ok(response) => {
            eprintln!("jira: {path} was refused: {}", response.status());
            None
        }
        Err(error) => {
            eprintln!("jira: {path} didn't get through: {}", error.without_url());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("v0:{timestamp}:").as_bytes());
        mac.update(body);
        let hex: String = mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
        format!("v0={hex}")
    }

    #[test]
    fn a_slack_request_counts_only_signed_and_fresh() {
        let body = br#"{"type":"event_callback"}"#;
        let signature = sign("shh", "1000", body);
        assert!(slack_signature_is_valid("shh", "1000", body, &signature, 1000));
        assert!(slack_signature_is_valid("shh", "1000", body, &signature, 1000 + SLACK_REQUEST_AGE_SECONDS));
        // Replayed later, signed with another secret, changed on the way, or
        // not signed at all.
        assert!(!slack_signature_is_valid("shh", "1000", body, &signature, 1001 + SLACK_REQUEST_AGE_SECONDS));
        assert!(!slack_signature_is_valid("other", "1000", body, &signature, 1000));
        assert!(!slack_signature_is_valid("shh", "1000", br#"{"type":"event_callback" }"#, &signature, 1000));
        assert!(!slack_signature_is_valid("shh", "1001", body, &signature, 1000));
        assert!(!slack_signature_is_valid("shh", "1000", body, "", 1000));
        assert!(!slack_signature_is_valid("shh", "soon", body, &signature, 1000));
    }

    #[test]
    fn a_slack_message_reads_as_it_was_typed() {
        assert_eq!(slack_plain_text("<@UBOT> fix the failing test", "UBOT"), "fix the failing test");
        assert_eq!(slack_plain_text("<@UBOT> ask: what does <@U2|bob> own in <#C1|shop>?", "UBOT"), "ask: what does @bob own in #shop?");
        assert_eq!(slack_plain_text("<@UBOT> see <https://example.test/a|the page> &amp; a &lt;div&gt;", "UBOT"), "see https://example.test/a & a <div>");
        assert_eq!(slack_plain_text("<@UBOT> <!channel> hello", "UBOT"), "hello");
        assert_eq!(slack_plain_text("<@UBOT> a stray < stays", "UBOT"), "a stray < stays");
    }

    #[test]
    fn a_task_names_its_way_of_working_or_goes_to_the_cloud() {
        assert_eq!(mode_and_task("fix the failing test"), ("cloud", "fix the failing test".to_string()));
        assert_eq!(mode_and_task("Ask: how is tax worked out?"), ("ask", "how is tax worked out?".to_string()));
        assert_eq!(mode_and_task("plan : split the checkout"), ("plan", "split the checkout".to_string()));
        assert_eq!(mode_and_task("cloud: run the tests"), ("cloud", "run the tests".to_string()));
        // Only the word with its colon: "plan the release" is a task.
        assert_eq!(mode_and_task("plan the release"), ("cloud", "plan the release".to_string()));
        assert_eq!(mode_and_task("ask:"), ("ask", String::new()));
        assert_eq!(mode_and_task("é"), ("cloud", "é".to_string()));
    }

    #[test]
    fn a_jira_comment_is_a_task_only_when_written_for_i() {
        assert_eq!(jira_task("/i fix the tests"), Some("fix the tests".to_string()));
        assert_eq!(jira_task("  @I plan: split the checkout"), Some("plan: split the checkout".to_string()));
        assert_eq!(jira_task("/I: do it"), Some("do it".to_string()));
        assert_eq!(jira_task("/i"), Some(String::new()));
        assert_eq!(jira_task("I: fix the tests"), Some("fix the tests".to_string()));
        assert_eq!(jira_task("i:ask: why is it slow?"), Some("ask: why is it slow?".to_string()));
        // What this server writes itself is never a task.
        assert_eq!(jira_task(&format!("{JIRA_REPLY_MARK} /i fix the tests")), None);
        assert_eq!(jira_task(&format!("{JIRA_REPLY_MARK} Working on it in Shop Front (Plan).")), None);
        assert_eq!(jira_task("I think this is done"), None);
        assert_eq!(jira_task("/invoice is wrong"), None);
        assert_eq!(jira_task(""), None);
        assert!(is_issue_key("SHOP-12"));
        assert!(is_issue_key("A1_B-7"));
        assert!(!is_issue_key("SHOP-12/../../x"));
        assert!(!is_issue_key("-12"));
        assert!(!is_issue_key("SHOP"));
    }

    #[test]
    fn jira_text_is_read_plain_or_as_a_tree() {
        assert_eq!(jira_text(&json!("plain words")), "plain words");
        let tree = json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "/i fix "}, {"type": "text", "text": "the tests"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "today"}]},
        ]});
        assert_eq!(jira_text(&tree), "/i fix the tests\ntoday\n");
        assert_eq!(jira_text(&Value::Null), "");
    }

    #[test]
    fn an_answer_is_written_the_way_each_place_shows_it() {
        let answer = "## Done\nI changed **two** files:\n- `shop/cart.py`\n- shop/money.py <!channel> & more";
        assert_eq!(for_slack(answer), "*Done*\nI changed *two* files:\n• `shop/cart.py`\n• shop/money.py &lt;!channel&gt; &amp; more");
        assert_eq!(for_jira(answer), "*Done*\nI changed *two* files:\n- {{shop/cart.py}}\n- shop/money.py <!channel> & more");
    }

    fn run(user: &str, id: &str, goal: &str, status: &str) -> AgentRun {
        AgentRun {
            user_id: user.to_string(),
            run_id: id.to_string(),
            agent: "My AI".to_string(),
            goal: goal.to_string(),
            status: status.to_string(),
            files: vec!["shop/cart.py".to_string()],
            summary: Some("Fixed it.".to_string()),
            reviews: Vec::new(),
            started_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            tokens: None,
            remember: false,
        }
    }

    #[test]
    fn a_run_is_tied_to_the_task_it_answers() {
        let outside = Outside::default();
        let place = Place::Slack { channel: "C1".to_string(), thread: "1.0".to_string() };
        let id = outside.wait_for("alice", "s", "cloud", "fix the failing test\n\nmore", place.clone());
        assert_eq!(outside.waiting_for("alice"), 1);

        // Somebody else's run, another session's, and one about something else aren't it.
        assert_eq!(outside.match_run("s", &run("bob", "r0", "Cloud: fix the failing test", "running")), None);
        assert_eq!(outside.match_run("other", &run("alice", "r0", "Cloud: fix the failing test", "running")), None);
        assert_eq!(outside.match_run("s", &run("alice", "r0", "Cloud: tidy the readme", "running")), None);
        // Nor is one that began before the ask.
        let mut old = run("alice", "r0", "Cloud: fix the failing test", "running");
        old.started_at = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        assert_eq!(outside.match_run("s", &old), None);

        let started = outside.match_run("s", &run("alice", "r1", "Cloud: fix the failing test\n\nmore", "running"));
        assert_eq!(started, Some((place.clone(), News::Started { session_id: "s".to_string(), mode: "cloud" })));
        // Its later news while it runs says nothing new; a started task isn't given up on.
        assert_eq!(outside.match_run("s", &run("alice", "r1", "Cloud: fix the failing test", "running")), None);
        assert_eq!(outside.give_up_unstarted(id), None);
        assert_eq!(outside.match_run("s", &run("alice", "r1", "Cloud: fix the failing test", "done")), Some((place.clone(), News::Finished)));
        assert_eq!(outside.waiting_for("alice"), 0);
        // And then it's over: nothing is said twice.
        assert_eq!(outside.match_run("s", &run("alice", "r1", "Cloud: fix the failing test", "done")), None);

        // A task no run starts for is let go of, once.
        let id = outside.wait_for("alice", "s", "ask", "how is tax worked out?", place.clone());
        assert_eq!(outside.give_up_unstarted(id), Some(place.clone()));
        assert_eq!(outside.give_up_unstarted(id), None);
        // A run that is over the first time it's heard of still answers.
        outside.wait_for("alice", "s", "ask", "how is tax worked out?", place.clone());
        assert_eq!(outside.match_run("s", &run("alice", "r2", "Ask: how is tax worked out?", "failed")), Some((place, News::Finished)));
    }

    #[test]
    fn a_task_s_end_reads_plainly() {
        let files = vec!["shop/cart.py".to_string()];
        assert_eq!(result_text("done", Some(" Fixed it. "), &files), "Fixed it.\n\nChanged: shop/cart.py");
        assert_eq!(result_text("failed", Some("no key"), &[]), "It didn't finish: no key");
        assert_eq!(result_text("failed", None, &[]), "It didn't finish: something went wrong on your computer.");
        let many: Vec<String> = (0..10).map(|n| format!("f{n}.py")).collect();
        assert_eq!(result_text("stopped", Some("x"), &many), "Stopped on your computer.\n\nChanged: f0.py, f1.py, f2.py, f3.py, f4.py, f5.py, f6.py, f7.py and 2 more");
        assert_eq!(result_text("done", Some("  "), &[]), "Done.");
    }

    #[test]
    fn a_computer_s_own_word_on_a_task_is_tied_to_it() {
        let outside = Outside::default();
        let place = Place::Jira { issue: "SHOP-12".to_string() };
        let id = outside.wait_for("alice", "s", "plan", "split the checkout", place.clone());
        let ask = format!("{ASK_ID_PREFIX}{id}");
        assert!(outside.knows(&ask));
        assert!(!outside.knows("phone"));
        assert!(!outside.knows("o999"));
        // Only its own person's computer, in the session it went to, speaks for it.
        assert_eq!(outside.match_update("s", "bob", &ask, "done"), None);
        assert_eq!(outside.match_update("other", "alice", &ask, "done"), None);
        assert_eq!(outside.match_update("s", "alice", &ask, "started"), Some((place.clone(), News::Started { session_id: "s".to_string(), mode: "plan" })));
        // Said once: the run's own news of starting adds nothing, and it isn't given up on.
        assert_eq!(outside.match_update("s", "alice", &ask, "started"), None);
        assert_eq!(outside.match_run("s", &run("alice", "r1", "Plan: split the checkout", "running")), None);
        assert_eq!(outside.give_up_unstarted(id), None);
        assert_eq!(outside.match_update("s", "alice", &ask, "done"), Some((place.clone(), News::Finished)));
        // Over: the run's own end, coming after, says nothing twice.
        assert_eq!(outside.match_run("s", &run("alice", "r1", "Plan: split the checkout", "done")), None);
        assert!(!outside.knows(&ask));

        let id = outside.wait_for("alice", "s", "ask", "why is it slow?", place.clone());
        assert_eq!(outside.match_update("s", "alice", &format!("{ASK_ID_PREFIX}{id}"), "refused"), Some((place, News::Refused)));
        assert_eq!(outside.waiting_for("alice"), 0);
        let id = outside.wait_for("alice", "s", "ask", "never handed over", Place::Jira { issue: "A-1".to_string() });
        outside.forget(id);
        assert_eq!(outside.waiting_for("alice"), 0);
    }

    #[test]
    fn a_repeat_of_an_event_isn_t_taken_again() {
        let outside = Outside::default();
        assert!(outside.first_time("slack:Ev1".to_string()));
        assert!(!outside.first_time("slack:Ev1".to_string()));
        assert!(outside.first_time("slack:Ev2".to_string()));
    }

    #[test]
    fn a_jira_site_is_called_over_https() {
        assert_eq!(jira_site("team.atlassian.net/"), Some("https://team.atlassian.net".to_string()));
        assert_eq!(jira_site("https://team.atlassian.net"), Some("https://team.atlassian.net".to_string()));
        assert_eq!(jira_site("http://127.0.0.1:9000/jira"), Some("http://127.0.0.1:9000/jira".to_string()));
        assert_eq!(jira_site("http://team.atlassian.net"), None);
        assert!(is_comment_id("10042") && !is_comment_id("") && !is_comment_id("10042/../x") && !is_comment_id(&"9".repeat(30)));
        let outside = Outside::default();
        assert!((0..JIRA_CHECKS_A_MINUTE).all(|_| outside.may_ask_jira()));
        assert!(!outside.may_ask_jira(), "no more this minute");
    }
}
