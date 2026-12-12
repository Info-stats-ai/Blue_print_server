//! Who uses I and how much: what the owner shows when asked for numbers.
//!
//! Counted: the days an account had the app open, its time alone and in
//! sessions, each stay in a session this server carried, and how many
//! installers and website pages were fetched. Never counted: code, file
//! names, messages, or anyone's network address.

use axum::Json;
use axum::extract::{ConnectInfo, Extension, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::net::SocketAddr;

use crate::AppState;
use crate::auth::AuthUser;
use crate::errors::AppError;
use crate::models::OkResponse;

/// What the app sends: once when it starts (`open`), then every few minutes
/// while a project is in front (`beat`), with how the person is working.
#[derive(Debug, Deserialize)]
pub struct Ping {
    pub event: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub minutes: Option<u32>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    /// What was done in the app since the last beat: a name for each kind of
    /// thing ("asked_their_ai") and how many times. Names and counts only.
    #[serde(default)]
    pub did: Option<std::collections::HashMap<String, u64>>,
}

/// The most kinds of thing one beat may name, and the most times for one.
const MOST_KINDS_A_BEAT: usize = 60;
const MOST_TIMES_A_BEAT: u64 = 10_000;

/// A name the app gave for something done in it, kept if it is one: lower
/// case letters, digits and underscores, not long.
fn feature_name(name: &str) -> Option<String> {
    let fits = !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    fits.then(|| name.to_string())
}

/// Adds what one beat says was done in the app to that person's day.
async fn record_did(pool: &SqlitePool, user_id: &str, did: std::collections::HashMap<String, u64>) -> Result<(), sqlx::Error> {
    let mut named: Vec<(String, u64)> = did.into_iter().filter_map(|(name, times)| Some((feature_name(&name)?, times.min(MOST_TIMES_A_BEAT)))).filter(|(_, times)| *times > 0).collect();
    named.sort();
    for (feature, times) in named.into_iter().take(MOST_KINDS_A_BEAT) {
        sqlx::query(
            "INSERT INTO feature_days (user_id, day, feature, count) VALUES (?, date('now'), ?, ?) \
             ON CONFLICT(user_id, day, feature) DO UPDATE SET count = count + excluded.count",
        )
        .bind(user_id)
        .bind(&feature)
        .bind(times as i64)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The most minutes one beat may add: the app sends one every ten.
const MOST_MINUTES_A_BEAT: u32 = 15;

/// Only letters, digits, dots and dashes, and not much of them: these two
/// come from the app and are shown back to the owner.
fn short_label(text: Option<String>) -> String {
    text.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).take(24).collect()
}

/// `POST /usage/ping`, signed in.
pub async fn ping(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Json(ping): Json<Ping>,
) -> Result<Json<OkResponse>, AppError> {
    let opened = i64::from(ping.event == "open");
    // Time in a session is measured here, from the connection itself, so
    // only time alone is taken from the app.
    let solo = match (ping.event.as_str(), ping.mode.as_deref()) {
        ("beat", Some("solo")) => i64::from(ping.minutes.unwrap_or(0).min(MOST_MINUTES_A_BEAT)),
        _ => 0,
    };
    // "1.26.0+stable.<commit>" is stored as "1.26.0".
    let version = ping.version.map(|version| version.split('+').next().unwrap_or_default().to_string());
    record_ping(&state.pool, &user_id, opened, solo, &short_label(version), &short_label(ping.os)).await?;
    if let Some(did) = ping.did {
        record_did(&state.pool, &user_id, did).await?;
    }
    Ok(Json(OkResponse { ok: true }))
}

async fn record_ping(pool: &SqlitePool, user_id: &str, opened: i64, solo: i64, version: &str, os: &str) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO usage_days (user_id, day, opens, solo_minutes, app_version, os) \
         VALUES (?, date('now'), ?, ?, ?, ?) \
         ON CONFLICT(user_id, day) DO UPDATE SET \
           opens = opens + excluded.opens, \
           solo_minutes = solo_minutes + excluded.solo_minutes, \
           app_version = CASE WHEN excluded.app_version = '' THEN app_version ELSE excluded.app_version END, \
           os = CASE WHEN excluded.os = '' THEN os ELSE excluded.os END",
    )
    .bind(user_id)
    .bind(opened)
    .bind(solo)
    .bind(version)
    .bind(os)
    .execute(pool)
    .await?;
    seen(pool, user_id).await;
    Ok(())
}

/// The account was just here.
async fn seen(pool: &SqlitePool, user_id: &str) {
    if let Err(error) = sqlx::query("UPDATE users SET last_seen_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?").bind(user_id).execute(pool).await {
        eprintln!("usage: couldn't note when an account was last here: {error}");
    }
}

/// How an account signs in (github, google or email), noted the first time
/// it is known.
pub async fn signed_in_with(pool: &SqlitePool, user_id: &str, how: &str) {
    if let Err(error) = sqlx::query("UPDATE users SET signed_in_with = ? WHERE id = ? AND signed_in_with = ''").bind(how).bind(user_id).execute(pool).await {
        eprintln!("usage: couldn't note how an account signs in: {error}");
    }
}

/// Where this server runs, as its host names it.
fn region() -> String {
    std::env::var("RAILWAY_REPLICA_REGION").unwrap_or_else(|_| "local".to_string())
}

/// Someone's app connected to a session: the stay starts. Returns what
/// `left` needs to end it.
pub async fn arrived(pool: &SqlitePool, session_id: &str, user_id: &str) -> Option<i64> {
    seen(pool, user_id).await;
    sqlx::query(
        "INSERT INTO session_stays (session_id, user_id, joined_at, region) \
         VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), ?)",
    )
    .bind(session_id)
    .bind(user_id)
    .bind(region())
    .execute(pool)
    .await
    .map(|done| done.last_insert_rowid())
    .map_err(|error| eprintln!("usage: couldn't note a stay: {error}"))
    .ok()
}

/// The connection is gone: the stay ends.
pub async fn left(pool: &SqlitePool, stay: Option<i64>) {
    let Some(stay) = stay else {
        return;
    };
    if let Err(error) = sqlx::query("UPDATE session_stays SET left_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ? AND left_at IS NULL")
        .bind(stay)
        .execute(pool)
        .await
    {
        eprintln!("usage: couldn't end a stay: {error}");
    }
}

/// At start: whoever was connected when the server last stopped is no
/// longer, as of now. (A restart takes seconds, so "now" is close.)
pub async fn end_stays_left_open(pool: &SqlitePool) {
    if let Err(error) =
        sqlx::query("UPDATE session_stays SET left_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE left_at IS NULL").execute(pool).await
    {
        eprintln!("usage: couldn't end the stays left open: {error}");
    }
}

/// Where the installers are published: the newest release's files, under
/// names that stay the same from one release to the next.
const RELEASES: &str = "https://github.com/Info-stats-ai/i-ide-releases/releases/latest/download";
const INSTALLERS: [(&str, &str, &str); 3] = [
    ("mac", "DOWNLOAD_MAC", "I-mac-arm64.dmg"),
    ("windows", "DOWNLOAD_WINDOWS", "I-windows-x64-setup.exe"),
    ("linux", "DOWNLOAD_LINUX", "I-linux-x86_64.tar.gz"),
];

/// Which of them the newest release holds, as last looked. All three are
/// out, so each counts as there until a look says it isn't: a server that
/// has just started, or can't reach the releases page for a moment, doesn't
/// tell visitors there is nothing to download.
static PUBLISHED: [std::sync::atomic::AtomicBool; 3] =
    [std::sync::atomic::AtomicBool::new(true), std::sync::atomic::AtomicBool::new(true), std::sync::atomic::AtomicBool::new(true)];

/// Where each platform's installer is fetched from, if it is offered: the
/// newest published release, or a link set for that platform (`DOWNLOAD_MAC`
/// and so on), so the files can sit on any host.
pub fn installer(platform: &str) -> Option<String> {
    let at = INSTALLERS.iter().position(|(name, _, _)| *name == platform)?;
    let (_, setting, file) = INSTALLERS[at];
    let set = std::env::var(setting).ok().map(|link| link.trim().to_string()).filter(|link| link.starts_with("https://"));
    set.or_else(|| PUBLISHED[at].load(std::sync::atomic::Ordering::Relaxed).then(|| format!("{RELEASES}/{file}")))
}

/// The token that reads the releases page (`RELEASES_TOKEN`), when the owner
/// has set one. With it the installers can be kept private: nobody fetches
/// one without going through this site, so every download has a name on it.
fn releases_token() -> Option<String> {
    std::env::var("RELEASES_TOKEN").ok().map(|token| token.trim().to_string()).filter(|token| !token.is_empty())
}

/// Where GitHub's own interface keeps each installer of the newest release
/// (Mac, Windows, Linux), as last looked: asked there with the token, it
/// answers with an address for the file that works for a few minutes.
static INSTALLER_ADDRESSES: [std::sync::RwLock<Option<String>>; 3] = [std::sync::RwLock::new(None), std::sync::RwLock::new(None), std::sync::RwLock::new(None)];

/// A release's files as GitHub lists them: each one's name, GitHub's running
/// count of how often it was fetched, and where its interface keeps it.
fn release_files(release: &Value) -> Vec<(String, i64, String)> {
    release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|asset| Some((asset["name"].as_str()?.to_string(), asset["download_count"].as_i64()?, asset["url"].as_str()?.to_string())))
        .collect()
}

/// The newest release's files. `None` when GitHub couldn't be asked.
async fn newest_release_files(client: &reqwest::Client) -> Option<Vec<(String, i64, String)>> {
    let mut ask = client
        .get("https://api.github.com/repos/Info-stats-ai/i-ide-releases/releases/latest")
        .header(reqwest::header::USER_AGENT, "i-ide-site")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json");
    if let Some(token) = releases_token() {
        ask = ask.bearer_auth(token);
    }
    let answer = ask.send().await.ok()?;
    // Said once when it changes, not every five minutes: a token that has
    // run out, or can't read the page, shows here.
    static LAST: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let status = answer.status();
    if LAST.swap(status.as_u16(), std::sync::atomic::Ordering::Relaxed) != status.as_u16() {
        match status.is_success() {
            true => println!("installers: the releases page was read"),
            false => eprintln!("installers: the releases page couldn't be read ({status}); is RELEASES_TOKEN still good?"),
        }
    }
    if !status.is_success() {
        return None;
    }
    Some(release_files(&answer.json::<Value>().await.ok()?))
}

/// `GET /download/ready`: whether each installer can be handed out right
/// now, so a look from outside can tell before a visitor finds out. With
/// the owner's token, "one_by_one" says GitHub gave an address of its own
/// for the file. No address is shown. Asked at most once a minute.
pub async fn ready() -> Json<Value> {
    static LAST: std::sync::Mutex<Option<(std::time::Instant, Value)>> = std::sync::Mutex::new(None);
    if let Ok(last) = LAST.lock()
        && let Some((at, answer)) = last.as_ref()
        && at.elapsed() < std::time::Duration::from_secs(60)
    {
        return Json(answer.clone());
    }
    let with_token = releases_token().is_some();
    let mut systems = serde_json::Map::new();
    for (at, (platform, _, _)) in INSTALLERS.iter().enumerate() {
        let one_by_one = with_token && passing_link(at).await.is_some();
        systems.insert(platform.to_string(), json!({ "offered": installer(platform).is_some(), "one_by_one": one_by_one }));
    }
    let answer = json!({ "with_token": with_token, "systems": systems });
    if let Ok(mut last) = LAST.lock() {
        *last = Some((std::time::Instant::now(), answer.clone()));
    }
    Json(answer)
}

/// An address for `platform`'s installer that works for a few minutes, for
/// one person who has just been let through. Only with the owner's token;
/// `None` otherwise, and the public address is used.
async fn passing_link(at: usize) -> Option<String> {
    let token = releases_token()?;
    let address = INSTALLER_ADDRESSES[at].read().ok()?.clone()?;
    // GitHub answers with where the file is; the browser is sent there, the
    // file itself never passes through this server.
    static ASKER: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    let asker = ASKER
        .get_or_init(|| reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(std::time::Duration::from_secs(15)).build().ok())
        .as_ref()?;
    let answer = asker
        .get(address)
        .bearer_auth(token)
        .header(reqwest::header::USER_AGENT, "i-ide-site")
        .header(reqwest::header::ACCEPT, "application/octet-stream")
        .send()
        .await
        .ok()?;
    if !answer.status().is_redirection() {
        eprintln!("usage: GitHub didn't hand out an installer's address: {}", answer.status());
        return None;
    }
    answer.headers().get(reqwest::header::LOCATION)?.to_str().ok().filter(|link| link.starts_with("https://")).map(str::to_string)
}

/// Adds what GitHub's count for `platform`'s installer grew by since the
/// last look. The first look only notes where the count stands.
async fn note_fetches(pool: &SqlitePool, platform: &str, count: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO github_fetches (platform, latest_count) VALUES (?, ?) \
         ON CONFLICT(platform) DO UPDATE SET \
           fetched = fetched + CASE WHEN excluded.latest_count >= latest_count THEN excluded.latest_count - latest_count ELSE excluded.latest_count END, \
           latest_count = excluded.latest_count",
    )
    .bind(platform)
    .bind(count)
    .execute(pool)
    .await?;
    Ok(())
}

/// Keeps `PUBLISHED` true to the newest release: a platform's download
/// appears on the site within minutes of its file being published, and
/// goes away if it is taken down. A look that fails changes nothing.
///
/// It asks GitHub for the release's list of files, never for a file itself:
/// GitHub counts every request for a file as a download, and a look every
/// five minutes had made up nearly all of that count.
pub fn spawn_installer_watch(pool: SqlitePool, client: reqwest::Client) {
    tokio::spawn(async move {
        println!(
            "installers: {}",
            if releases_token().is_some() { "handed out one person at a time, with RELEASES_TOKEN" } else { "at their public addresses (no RELEASES_TOKEN)" }
        );
        loop {
            if let Some(files) = newest_release_files(&client).await {
                for (at, (platform, _, file)) in INSTALLERS.iter().enumerate() {
                    let found = files.iter().find(|(name, ..)| name == file);
                    PUBLISHED[at].store(found.is_some(), std::sync::atomic::Ordering::Relaxed);
                    if let Ok(mut address) = INSTALLER_ADDRESSES[at].write() {
                        *address = found.map(|(_, _, address)| address.clone());
                    }
                    if let Some((_, count, _)) = found
                        && let Err(error) = note_fetches(&pool, platform, *count).await
                    {
                        eprintln!("usage: couldn't note GitHub's count for {platform}: {error}");
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5 * 60)).await;
        }
    });
}

/// What an install line adds to the address it fetches the installer from.
#[derive(Debug, Default, Deserialize)]
pub struct DownloadQuery {
    /// A signed-in person's own line carries their key.
    #[serde(default)]
    pub key: Option<String>,
    /// An invite's line carries the session's code.
    #[serde(default)]
    pub join: Option<String>,
}

/// The key that stands for `user_id` in their install line, made the first
/// time the download page shows them one.
pub async fn install_key(pool: &SqlitePool, user_id: &str) -> Option<String> {
    let kept = || sqlx::query_scalar::<_, String>("SELECT key FROM install_keys WHERE user_id = ?").bind(user_id).fetch_optional(pool);
    if let Ok(Some(key)) = kept().await {
        return Some(key);
    }
    let key: String = uuid::Uuid::new_v4().simple().to_string().chars().take(20).collect();
    if let Err(error) = sqlx::query("INSERT OR IGNORE INTO install_keys (key, user_id) VALUES (?, ?)").bind(&key).bind(user_id).execute(pool).await {
        eprintln!("usage: couldn't make an install key: {error}");
        return None;
    }
    kept().await.ok().flatten()
}

/// Who is asking for an installer, and how: signed in on the site, holding
/// their own install line, or invited to a live session (they sign in inside
/// the app, moments later). `None`: nobody we know, so sign-in comes first.
async fn downloader(state: &AppState, headers: &HeaderMap, query: &DownloadQuery) -> Option<(Option<String>, &'static str, Option<String>)> {
    if let Some(user_id) = crate::site::site_user(headers, &state.jwt_secret) {
        return Some((Some(user_id), "site", None));
    }
    if let Some(key) = query.key.as_deref().filter(|key| !key.is_empty() && key.len() <= 64 && key.chars().all(|c| c.is_ascii_alphanumeric())) {
        let owner: Option<String> = sqlx::query_scalar("SELECT user_id FROM install_keys WHERE key = ?").bind(key).fetch_optional(&state.pool).await.ok().flatten();
        if let Some(user_id) = owner {
            return Some((Some(user_id), "line", None));
        }
    }
    if let Some(code) = query.join.as_deref().and_then(crate::handlers::normalize_join_code) {
        let live: Option<String> =
            sqlx::query_scalar("SELECT id FROM sessions WHERE join_code = ? AND ended_at IS NULL").bind(&code).fetch_optional(&state.pool).await.ok().flatten();
        if live.is_some() {
            return Some((None, "invite", live));
        }
    }
    None
}

/// Whose invite a download came through, in words: the session's owner and
/// its name. Empty when it wasn't an invite. (For a query that joins
/// `sessions` to `downloads`.)
const INVITED_BY: &str = "COALESCE((SELECT COALESCE(NULLIF(owner.name, ''), owner.email) FROM users owner WHERE owner.id = sessions.owner_id) || ', session \"' || sessions.name || '\"', '')";

/// What a terminal is told when it asks for an installer without saying who
/// it is for.
pub const SIGN_IN_FIRST: &str = "Sign in at https://i-ide.dev/download to download I: the page then gives you your own install line.\n";

/// `GET /download/{platform}`: for someone signed in, counts the download
/// under their name and sends them to the file. Anyone else is sent to sign
/// in first (a browser), or told to (a terminal).
pub async fn download(
    State(state): State<AppState>,
    method: axum::http::Method,
    headers: HeaderMap,
    Path(platform): Path<String>,
    axum::extract::Query(query): axum::extract::Query<DownloadQuery>,
) -> Response {
    let link = installer(&platform);
    send_installer(&state, method, &headers, &platform, &query, link).await
}

/// The answer to a request for `platform`'s installer, which is at `link`
/// when it is on offer.
async fn send_installer(state: &AppState, method: axum::http::Method, headers: &HeaderMap, platform: &str, query: &DownloadQuery, link: Option<String>) -> Response {
    let Some(link) = link else {
        return Redirect::temporary("/download").into_response();
    };
    let Some((user_id, via, session_id)) = downloader(state, headers, query).await else {
        // A look at where the link goes (a link preview, a checker) gets the page.
        if method != axum::http::Method::GET {
            return Redirect::temporary("/download").into_response();
        }
        return if header_text(headers, header::ACCEPT).contains("text/html") {
            Redirect::temporary(&format!("/auth/signin?download={platform}")).into_response()
        } else {
            (StatusCode::UNAUTHORIZED, SIGN_IN_FIRST).into_response()
        };
    };
    // A look at where the link goes isn't a download.
    if method != axum::http::Method::GET {
        return Redirect::temporary(&link).into_response();
    }
    if let Err(error) = sqlx::query(
        "INSERT INTO download_days (day, platform, count) VALUES (date('now'), ?, 1) \
         ON CONFLICT(day, platform) DO UPDATE SET count = count + 1",
    )
    .bind(platform)
    .execute(&state.pool)
    .await
    {
        eprintln!("usage: couldn't count a download: {error}");
    }
    if let Err(error) = sqlx::query("INSERT INTO downloads (user_id, platform, via, session_id) VALUES (?, ?, ?, ?)")
        .bind(&user_id)
        .bind(platform)
        .bind(via)
        .bind(&session_id)
        .execute(&state.pool)
        .await
    {
        eprintln!("usage: couldn't note who downloaded: {error}");
    }
    let counter = match platform {
        "mac" => &NEW_DOWNLOADS[0],
        "windows" => &NEW_DOWNLOADS[1],
        _ => &NEW_DOWNLOADS[2],
    };
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // With the owner's token the file has no public address: this person
    // gets one of their own, good for a few minutes.
    let at = INSTALLERS.iter().position(|(name, _, _)| *name == platform).unwrap_or(0);
    let link = passing_link(at).await.unwrap_or(link);
    Redirect::temporary(&link).into_response()
}

/// Downloads since the owner was last written to: Mac, Windows, Linux.
static NEW_DOWNLOADS: [std::sync::atomic::AtomicU64; 3] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// How often the owner hears what is new: one email for everything since
/// the last, so a busy day is a few dozen emails at most and the free
/// allowance of the email service is left for invites.
const OWNER_NOTE_EVERY: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// What happened since `since`, as the email to the owner says it; nothing
/// when nothing did.
async fn owner_note(pool: &SqlitePool, since: &str, downloads: [u64; 3]) -> Result<Option<(String, String)>, sqlx::Error> {
    let accounts: Vec<(String, String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT email, signed_in_with, name, company, phone FROM users WHERE {PEOPLE} AND julianday(created_at) > julianday(?) ORDER BY created_at LIMIT 50"
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    let said: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT kind, CASE WHEN feedback.email != '' THEN feedback.email ELSE COALESCE((SELECT email FROM users WHERE id = feedback.user_id), 'someone') END, text \
         FROM feedback WHERE julianday(created_at) > julianday(?) ORDER BY id LIMIT 20",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    let who: Vec<(String, String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT COALESCE(users.name, ''), COALESCE(users.email, ''), downloads.platform, downloads.via, {INVITED_BY} FROM downloads \
         LEFT JOIN users ON users.id = downloads.user_id LEFT JOIN sessions ON sessions.id = downloads.session_id \
         WHERE julianday(downloads.created_at) > julianday(?) ORDER BY downloads.id LIMIT 50"
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    let downloaded: u64 = downloads.iter().sum();
    if downloaded == 0 && accounts.is_empty() && said.is_empty() {
        return Ok(None);
    }
    let counted = |count: usize, one: &str, many: &str| if count == 1 { format!("1 {one}") } else { format!("{count} {many}") };
    let mut headline = Vec::new();
    let mut text = String::new();
    if downloaded > 0 {
        headline.push(counted(downloaded as usize, "download", "downloads"));
        let parts: Vec<String> =
            [("Mac", downloads[0]), ("Windows", downloads[1]), ("Linux", downloads[2])].iter().filter(|(_, count)| *count > 0).map(|(name, count)| format!("{name} {count}")).collect();
        text.push_str(&format!("Downloads: {downloaded} ({})\n", parts.join(", ")));
        // Sign-in comes before a download, so each has a name on it; one
        // fetched through a session's invite signs in inside the app.
        let system = |platform: &str| match platform {
            "mac" => "Mac",
            "windows" => "Windows",
            _ => "Linux",
        };
        for (name, email, platform, via, invited_by) in &who {
            match (via.as_str(), email.is_empty()) {
                ("invite", _) | (_, true) if !invited_by.is_empty() => text.push_str(&format!("- invited by {invited_by}: {}\n", system(platform))),
                ("invite", _) | (_, true) => text.push_str(&format!("- through a session's invite: {}\n", system(platform))),
                _ => text.push_str(&format!("- {}{email}: {}\n", if name.is_empty() { String::new() } else { format!("{name}, ") }, system(platform))),
            }
        }
        text.push('\n');
    }
    if !accounts.is_empty() {
        headline.push(counted(accounts.len(), "new account", "new accounts"));
        text.push_str("New accounts:\n");
        for (email, how, name, company, phone) in &accounts {
            // Who they said they are, when they have said: name, company, phone.
            let who = [name.as_str(), company.as_str(), phone.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(", ");
            text.push_str(&format!(
                "- {}{email}{}\n",
                if who.is_empty() { String::new() } else { format!("{who}: ") },
                if how.is_empty() { String::new() } else { format!(" (signed in with {how})") }
            ));
        }
        text.push('\n');
    }
    if !said.is_empty() {
        headline.push(counted(said.len(), "message from a user", "messages from users"));
        text.push_str("What people told us:\n");
        for (kind, from, words) in &said {
            let words: String = words.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
            text.push_str(&format!("- {from} ({kind}): {words}\n"));
        }
        text.push('\n');
    }
    text.push_str("All the numbers: https://i-ide.dev/numbers\n");
    Ok(Some((format!("I: {}", headline.join(", ")), text)))
}

/// Starts the task that writes to the owner when there is something new:
/// downloads, new accounts, and what people said.
pub fn spawn_owner_notes(pool: SqlitePool, client: reqwest::Client) {
    tokio::spawn(async move {
        let now = || async { sqlx::query_scalar::<_, String>("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')").fetch_one(&pool).await.unwrap_or_default() };
        let mut since = now().await;
        loop {
            tokio::time::sleep(OWNER_NOTE_EVERY).await;
            let until = now().await;
            let downloads = [0, 1, 2].map(|at| NEW_DOWNLOADS[at].swap(0, std::sync::atomic::Ordering::Relaxed));
            match owner_note(&pool, &since, downloads).await {
                Ok(Some((subject, text))) => {
                    if let Err(error) = crate::email::notify_owner(&client, &subject, &text).await {
                        eprintln!("usage: couldn't write to the owner: {error:#}");
                    }
                }
                Ok(None) => {}
                Err(error) => eprintln!("usage: couldn't gather what is new for the owner: {error}"),
            }
            since = until;
        }
    });
}

/// What someone tells us on the feedback page.
#[derive(Debug, Deserialize)]
pub struct Feedback {
    pub text: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
}

/// The longest feedback kept.
const MOST_FEEDBACK_CHARS: usize = 4_000;

/// `POST /feedback/send`: anyone may send it; someone signed in is known by
/// their sign-in, not by what the form says.
pub async fn feedback(State(state): State<AppState>, headers: HeaderMap, Json(sent): Json<Feedback>) -> Result<Json<OkResponse>, AppError> {
    let text: String = sent.text.trim().chars().take(MOST_FEEDBACK_CHARS).collect();
    // A rating is one of two answers, nothing else.
    if sent.kind.as_deref() == Some("rating") && !matches!(text.as_str(), "good" | "could be better") {
        return Err(AppError::BadRequest("That isn't one of the two answers.".into()));
    }
    if text.chars().count() < 3 {
        return Err(AppError::BadRequest("Write a few words first.".into()));
    }
    let email = sent.email.unwrap_or_default().trim().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '@');
    if !email.is_empty() && (email.len() > 200 || !email.contains('@') || !email.chars().all(plain)) {
        return Err(AppError::BadRequest("That email address doesn't look right.".into()));
    }
    let kind = match sent.kind.as_deref() {
        Some("problem") => "problem",
        Some("idea") => "idea",
        // The app's own short question, "How is I working for you?".
        Some("rating") => "rating",
        _ => "other",
    };
    let user_id = header_text(&headers, header::AUTHORIZATION)
        .strip_prefix("Bearer ")
        .and_then(|token| crate::auth::decode_jwt(token, &state.jwt_secret).ok())
        .filter(|claims| claims.scope.is_none())
        .map(|claims| claims.sub);
    sqlx::query(
        "INSERT INTO feedback (created_at, user_id, email, kind, text, app_version, os) \
         VALUES (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), ?, ?, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(email)
    .bind(kind)
    .bind(text)
    .bind(short_label(sent.version))
    .bind(short_label(sent.os))
    .execute(&state.pool)
    .await?;
    Ok(Json(OkResponse { ok: true }))
}

/// Whether a path is one of the website's pages (not a picture, the search
/// index or a file for crawlers).
fn is_page(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    path.is_empty() || path == "/download" || path == "/feedback" || path == "/docs" || (path.starts_with("/docs/") && !path.starts_with("/docs/img/") && !path.ends_with(".json"))
}

fn looks_automated(agent: &str) -> bool {
    let agent = agent.to_ascii_lowercase();
    agent.is_empty() || ["bot", "crawl", "spider", "curl", "wget", "python", "monitor", "preview", "headless"].iter().any(|mark| agent.contains(mark))
}

/// A website page is being shown: counts the page, the visitor (once a day)
/// and the site they came from. Runs beside the answer, never before it.
pub fn count_page(state: &AppState, request: &Request) {
    let path = request.uri().path().trim_end_matches('/').to_string();
    let headers = request.headers();
    let agent = header_text(headers, header::USER_AGENT);
    if request.method() != axum::http::Method::GET || !is_page(&path) || looks_automated(&agent) {
        return;
    }
    let path = if path.is_empty() { "/".to_string() } else { path };
    let address = header_text(headers, "x-real-ip");
    let address = if address.is_empty() {
        request.extensions().get::<ConnectInfo<SocketAddr>>().map(|ConnectInfo(address)| address.ip().to_string()).unwrap_or_default()
    } else {
        address
    };
    let from = referrer_host(&header_text(headers, header::REFERER));
    let (pool, secret) = (state.pool.clone(), state.jwt_secret.clone());
    tokio::spawn(async move {
        let day: String = sqlx::query_scalar("SELECT date('now')").fetch_one(&pool).await.unwrap_or_default();
        let visitor = visitor_mark(&secret, &day, &address, &agent);
        let counted = async {
            sqlx::query("INSERT INTO page_view_days (day, path, count) VALUES (?, ?, 1) ON CONFLICT(day, path) DO UPDATE SET count = count + 1")
                .bind(&day)
                .bind(&path)
                .execute(&pool)
                .await?;
            sqlx::query("INSERT OR IGNORE INTO visitor_days (day, visitor) VALUES (?, ?)").bind(&day).bind(&visitor).execute(&pool).await?;
            if let Some(host) = from {
                sqlx::query("INSERT INTO referrer_days (day, host, count) VALUES (?, ?, 1) ON CONFLICT(day, host) DO UPDATE SET count = count + 1")
                    .bind(&day)
                    .bind(&host)
                    .execute(&pool)
                    .await?;
            }
            Ok::<(), sqlx::Error>(())
        };
        if let Err(error) = counted.await {
            eprintln!("usage: couldn't count a page view: {error}");
        }
    });
}

fn header_text(headers: &HeaderMap, name: impl axum::http::header::AsHeaderName) -> String {
    headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().trim().to_string()
}

/// The site a visitor came from, without the page or anything after it;
/// nothing for our own pages.
fn referrer_host(referrer: &str) -> Option<String> {
    let rest = referrer.strip_prefix("https://").or_else(|| referrer.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?.trim_start_matches("www.").to_ascii_lowercase();
    let plain = !host.is_empty() && host.len() <= 60 && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    (plain && host != "i-ide.dev").then_some(host)
}

/// One visitor on one day, as a mark that can't be turned back into their
/// address and is different the next day.
fn visitor_mark(secret: &str, day: &str, address: &str, agent: &str) -> String {
    let mut hash = Sha256::new();
    for part in [secret, day, address, agent] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hash.finalize().iter().take(12).map(|byte| format!("{byte:02x}")).collect()
}

fn same_key(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    // Every byte is looked at whatever the outcome, so how long this takes
    // says nothing about where a wrong key first differs.
    given.len() == expected.len() && given.iter().zip(expected).fold(0u8, |differs, (a, b)| differs | (a ^ b)) == 0
}

/// `GET /admin/numbers`: the owner's numbers, for whoever holds the key the
/// owner set as `NUMBERS_KEY`. With no key set there is no such page.
pub async fn numbers_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(expected) = std::env::var("NUMBERS_KEY").ok().filter(|key| key.len() >= 16) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let given = header_text(&headers, header::AUTHORIZATION);
    if !same_key(given.strip_prefix("Bearer ").unwrap_or_default(), &expected) {
        return (StatusCode::UNAUTHORIZED, "That key isn't right.").into_response();
    }
    match numbers(&state.pool).await {
        Ok(numbers) => ([(header::CACHE_CONTROL, "no-store")], Json(numbers)).into_response(),
        Err(error) => {
            eprintln!("usage: couldn't add up the numbers: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, "The numbers couldn't be added up.").into_response()
        }
    }
}

async fn one(pool: &SqlitePool, sql: &str) -> Result<f64, sqlx::Error> {
    let value: Option<f64> = sqlx::query_scalar(sql).fetch_one(pool).await?;
    Ok(value.unwrap_or(0.0))
}

/// People who had the app open or were in a session, in the last `days`
/// days counting today.
fn active_people(days: u32) -> String {
    let since = days.saturating_sub(1);
    format!(
        "SELECT CAST(COUNT(*) AS REAL) FROM (\
           SELECT user_id FROM usage_days WHERE day >= date('now', '-{since} days') \
           UNION SELECT user_id FROM session_stays WHERE date(joined_at) >= date('now', '-{since} days'))"
    )
}

fn in_window(column: &str, days: u32) -> String {
    format!("{column} >= date('now', '-{} days')", days.saturating_sub(1))
}

/// Accounts that are people: the server's own two (its AI and its
/// checkpoint keeper) are not.
const PEOPLE: &str = "email NOT LIKE '%@blueprint.invalid'";

/// Everything the owner is shown, added up from what is stored.
pub async fn numbers(pool: &SqlitePool) -> Result<Value, sqlx::Error> {
    let whole = |value: f64| value.round() as i64;
    let tenth = |value: f64| (value * 10.0).round() / 10.0;
    let stay_hours = "(julianday(COALESCE(left_at, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))) - julianday(joined_at)) * 24.0";

    let mut windows = serde_json::Map::new();
    for (name, days) in [("today", 1u32), ("last_7_days", 7), ("last_30_days", 30)] {
        let stays = in_window("date(joined_at)", days);
        let together = format!(
            "SELECT CAST(COUNT(*) AS REAL) FROM (SELECT session_id FROM session_stays WHERE {stays} GROUP BY session_id HAVING COUNT(DISTINCT user_id) >= 2)"
        );
        windows.insert(
            name.to_string(),
            json!({
                "active_people": whole(one(pool, &active_people(days)).await?),
                "new_accounts": whole(one(pool, &format!("SELECT CAST(COUNT(*) AS REAL) FROM users WHERE {PEOPLE} AND {}", in_window("date(created_at)", days))).await?),
                "people_in_sessions": whole(one(pool, &format!("SELECT CAST(COUNT(DISTINCT user_id) AS REAL) FROM session_stays WHERE {stays}")).await?),
                "sessions_used": whole(one(pool, &format!("SELECT CAST(COUNT(DISTINCT session_id) AS REAL) FROM session_stays WHERE {stays}")).await?),
                "sessions_with_two_or_more_people": whole(one(pool, &together).await?),
                "hours_in_sessions": tenth(one(pool, &format!("SELECT SUM({stay_hours}) FROM session_stays WHERE {stays}")).await?),
                "collisions_avoided": whole(one(pool, &format!("SELECT CAST(SUM(count) AS REAL) FROM conflict_daily WHERE kind IN ('divergence', 'lane_warning', 'agent_collision') AND {}", in_window("day", days))).await?),
                "connections_carried": whole(one(pool, &format!("SELECT CAST(COUNT(*) AS REAL) FROM session_stays WHERE {stays}")).await?),
                "hours_solo": tenth(one(pool, &format!("SELECT SUM(solo_minutes) / 60.0 FROM usage_days WHERE {}", in_window("day", days))).await?),
                "downloads": whole(one(pool, &format!("SELECT CAST(SUM(count) AS REAL) FROM download_days WHERE {}", in_window("day", days))).await?),
                "website_visitors": whole(one(pool, &format!("SELECT CAST(COUNT(*) AS REAL) FROM visitor_days WHERE {}", in_window("day", days))).await?),
                "website_page_views": whole(one(pool, &format!("SELECT CAST(SUM(count) AS REAL) FROM page_view_days WHERE {}", in_window("day", days))).await?),
            }),
        );
    }

    // Of the people active in the week before this one, how many were
    // active again this week.
    let before = "SELECT user_id FROM usage_days WHERE day >= date('now', '-13 days') AND day < date('now', '-6 days') \
                  UNION SELECT user_id FROM session_stays WHERE date(joined_at) >= date('now', '-13 days') AND date(joined_at) < date('now', '-6 days')";
    let this_week = "SELECT user_id FROM usage_days WHERE day >= date('now', '-6 days') \
                     UNION SELECT user_id FROM session_stays WHERE date(joined_at) >= date('now', '-6 days')";
    let week_before = one(pool, &format!("SELECT CAST(COUNT(*) AS REAL) FROM ({before})")).await?;
    let came_back = one(pool, &format!("SELECT CAST(COUNT(*) AS REAL) FROM ({before}) WHERE user_id IN ({this_week})")).await?;

    let days: Vec<(String, f64, f64, f64, f64, f64, f64)> = sqlx::query_as(&format!(
        "WITH RECURSIVE span(day) AS (SELECT date('now', '-29 days') UNION ALL SELECT date(day, '+1 day') FROM span WHERE day < date('now')) \
         SELECT span.day, \
           CAST((SELECT COUNT(*) FROM users WHERE {PEOPLE} AND date(created_at) = span.day) AS REAL), \
           CAST((SELECT COUNT(*) FROM (SELECT user_id FROM usage_days WHERE day = span.day UNION SELECT user_id FROM session_stays WHERE date(joined_at) = span.day)) AS REAL), \
           CAST((SELECT COUNT(DISTINCT user_id) FROM session_stays WHERE date(joined_at) = span.day) AS REAL), \
           COALESCE((SELECT SUM({stay_hours}) FROM session_stays WHERE date(joined_at) = span.day), 0.0), \
           CAST(COALESCE((SELECT SUM(count) FROM download_days WHERE day = span.day), 0) AS REAL), \
           CAST((SELECT COUNT(*) FROM visitor_days WHERE day = span.day) AS REAL) \
         FROM span ORDER BY span.day DESC"
    ))
    .fetch_all(pool)
    .await?;
    let days: Vec<Value> = days
        .into_iter()
        .map(|(day, accounts, active, in_sessions, hours, downloads, visitors)| {
            json!({
                "day": day,
                "new_accounts": whole(accounts),
                "active_people": whole(active),
                "people_in_sessions": whole(in_sessions),
                "hours_in_sessions": tenth(hours),
                "downloads": whole(downloads),
                "website_visitors": whole(visitors),
            })
        })
        .collect();

    let named = |rows: Vec<(String, f64)>, name: &str, count: &str| -> Vec<Value> {
        rows.into_iter().map(|(label, total)| json!({ name: if label.is_empty() { "unknown".to_string() } else { label }, count: whole(total) })).collect()
    };
    let regions: Vec<(String, f64)> =
        sqlx::query_as("SELECT region, CAST(COUNT(*) AS REAL) FROM session_stays GROUP BY region ORDER BY 2 DESC").fetch_all(pool).await?;
    let versions: Vec<(String, f64)> = sqlx::query_as(
        "SELECT app_version || ' ' || os, CAST(COUNT(DISTINCT user_id) AS REAL) FROM usage_days WHERE day >= date('now', '-29 days') GROUP BY 1 ORDER BY 2 DESC LIMIT 12",
    )
    .fetch_all(pool)
    .await?;
    let platforms: Vec<(String, f64)> =
        sqlx::query_as("SELECT platform, CAST(SUM(count) AS REAL) FROM download_days GROUP BY platform ORDER BY 2 DESC").fetch_all(pool).await?;
    let referrers: Vec<(String, f64)> = sqlx::query_as(
        "SELECT host, CAST(SUM(count) AS REAL) FROM referrer_days WHERE day >= date('now', '-29 days') GROUP BY host ORDER BY 2 DESC LIMIT 12",
    )
    .fetch_all(pool)
    .await?;
    let pages: Vec<(String, f64)> = sqlx::query_as(
        "SELECT path, CAST(SUM(count) AS REAL) FROM page_view_days WHERE day >= date('now', '-29 days') GROUP BY path ORDER BY 2 DESC LIMIT 12",
    )
    .fetch_all(pool)
    .await?;

    // The newest accounts, each with how much it has been used.
    // What people did in sessions in the last 30 days, from what the server
    // keeps anyway: who started a session, wrote, shared, saved, or set
    // their AI to work. One pass over each table, then looked up by person.
    let recent = "date(created_at) >= date('now', '-29 days')";
    let did = [
        ("Started a session", "sessions_started", format!("SELECT owner_id, COUNT(*) FROM sessions WHERE {recent} GROUP BY 1")),
        ("Joined a session", "sessions_joined", "SELECT user_id, COUNT(DISTINCT session_id) FROM session_stays WHERE date(joined_at) >= date('now', '-29 days') GROUP BY 1".to_string()),
        ("Sent a message", "messages", format!("SELECT sender, COUNT(*) FROM chat_messages WHERE {recent} GROUP BY 1")),
        ("Shared files with the team", "files_shared", format!("SELECT user_id, COUNT(*) FROM file_versions WHERE origin = 'share' AND {recent} GROUP BY 1")),
        ("Saved a change of their own", "own_changes", format!("SELECT user_id, COUNT(*) FROM file_versions WHERE (origin IS NULL OR origin = 'human') AND {recent} GROUP BY 1")),
        ("Had their AI change a file", "ai_changes", format!("SELECT user_id, COUNT(*) FROM file_versions WHERE origin = 'agent' AND {recent} GROUP BY 1")),
        ("Set their AI on a task", "ai_runs", "SELECT user_id, COUNT(*) FROM agent_runs WHERE date(started_at) >= date('now', '-29 days') GROUP BY 1".to_string()),
    ];
    let real_people: std::collections::HashSet<String> = sqlx::query_scalar(&format!("SELECT id FROM users WHERE {PEOPLE}")).fetch_all(pool).await?.into_iter().collect();
    let mut did_by_person: std::collections::HashMap<String, serde_json::Map<String, Value>> = std::collections::HashMap::new();
    let mut what_people_did = Vec::new();
    for (words, key, sql) in &did {
        let rows: Vec<(String, i64)> = sqlx::query_as(sql).fetch_all(pool).await?;
        let rows: Vec<(String, i64)> = rows.into_iter().filter(|(user_id, _)| real_people.contains(user_id)).collect();
        what_people_did.push(json!({ "what": words, "people": rows.len(), "times": rows.iter().map(|(_, times)| times).sum::<i64>() }));
        for (user_id, times) in rows {
            did_by_person.entry(user_id).or_default().insert(key.to_string(), json!(times));
        }
    }

    // What people use in the app itself, as the app counts it by name.
    let used: Vec<(String, i64, i64)> = sqlx::query_as(&format!(
        "SELECT feature, COUNT(DISTINCT user_id), SUM(count) FROM feature_days \
         WHERE day >= date('now', '-29 days') AND user_id IN (SELECT id FROM users WHERE {PEOPLE}) GROUP BY feature ORDER BY 3 DESC, 1 LIMIT 80"
    ))
    .fetch_all(pool)
    .await?;
    let what_people_use: Vec<Value> = used.into_iter().map(|(feature, people, times)| json!({ "what": feature.replace('_', " "), "people": people, "times": times })).collect();
    let used_by_person: std::collections::HashMap<String, i64> =
        sqlx::query_as::<_, (String, i64)>("SELECT user_id, SUM(count) FROM feature_days WHERE day >= date('now', '-29 days') GROUP BY user_id").fetch_all(pool).await?.into_iter().collect();

    // Downloads, system by system: how many had a name on them, how many
    // came through a session's invite, and how many GitHub says it served
    // in all (the rest were fetched by the file's own address, unsigned-in).
    let named_downloads: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT platform, SUM(user_id IS NOT NULL), SUM(via = 'invite') FROM downloads GROUP BY platform",
    )
    .fetch_all(pool)
    .await?;
    // GitHub's side, counted since the first look: every fetch of the file,
    // and how many of those this site sent there. The rest came by the
    // file's own address.
    let fetches: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT platform, strftime('%Y-%m-%d %H:%M', since), fetched, \
           (SELECT COUNT(*) FROM downloads WHERE downloads.platform = github_fetches.platform AND julianday(downloads.created_at) >= julianday(github_fetches.since)) \
         FROM github_fetches",
    )
    .fetch_all(pool)
    .await?;
    let downloads_by_system: Vec<Value> = INSTALLERS
        .iter()
        .map(|(platform, _, _)| {
            let (with_a_name, through_invites) = named_downloads.iter().find(|(name, _, _)| name == platform).map(|(_, named, invited)| (*named, *invited)).unwrap_or((0, 0));
            let mut row = json!({ "system": platform, "with_a_name": with_a_name, "through_an_invite": through_invites });
            if let Some((_, since, fetched, through_the_site)) = fetches.iter().find(|(name, ..)| name == platform) {
                row["github_counting_since"] = json!(since);
                row["fetched_from_github"] = json!(fetched);
                row["by_the_files_own_address"] = json!((fetched - through_the_site).max(0));
            }
            row
        })
        .collect();
    let recent_downloads: Vec<(String, String, String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT strftime('%Y-%m-%d %H:%M', downloads.created_at), COALESCE(users.name, ''), COALESCE(users.email, ''), downloads.platform, downloads.via, {INVITED_BY} \
         FROM downloads LEFT JOIN users ON users.id = downloads.user_id LEFT JOIN sessions ON sessions.id = downloads.session_id ORDER BY downloads.id DESC LIMIT 100"
    ))
    .fetch_all(pool)
    .await?;
    let recent_downloads: Vec<Value> = recent_downloads
        .into_iter()
        .map(|(when, name, email, system, via, invited_by)| {
            let who = match (email.is_empty(), invited_by.is_empty()) {
                (false, _) if name.is_empty() => email,
                (false, _) => format!("{name}, {email}"),
                (true, false) => format!("someone invited by {invited_by}"),
                (true, true) => "someone invited to a session".to_string(),
            };
            let how = match via.as_str() {
                "site" => "the site's button",
                "line" => "their install line",
                _ => "a session's invite",
            };
            json!({ "when": when, "who": who, "system": system, "how": how })
        })
        .collect();

    let people: Vec<(String, String, String, Option<String>, f64, f64, f64, String, String, String, String, String, String)> = sqlx::query_as(&format!(
        "SELECT users.email, users.signed_in_with, date(users.created_at), date(users.last_seen_at), \
           CAST((SELECT COUNT(*) FROM (SELECT day FROM usage_days WHERE user_id = users.id AND day >= date('now', '-29 days') \
                 UNION SELECT date(joined_at) FROM session_stays WHERE user_id = users.id AND date(joined_at) >= date('now', '-29 days'))) AS REAL), \
           COALESCE((SELECT SUM({stay_hours}) FROM session_stays WHERE user_id = users.id AND date(joined_at) >= date('now', '-29 days')), 0.0), \
           COALESCE((SELECT SUM(solo_minutes) / 60.0 FROM usage_days WHERE user_id = users.id AND day >= date('now', '-29 days')), 0.0), \
           COALESCE((SELECT app_version || ' ' || os FROM usage_days WHERE user_id = users.id ORDER BY day DESC LIMIT 1), ''), \
           users.name, users.company, users.phone, \
           COALESCE((SELECT group_concat(platform, ', ') FROM (SELECT DISTINCT platform FROM downloads WHERE user_id = users.id ORDER BY platform)), ''), \
           users.id \
         FROM users WHERE {PEOPLE} ORDER BY users.created_at DESC LIMIT 300"
    ))
    .fetch_all(pool)
    .await?;
    let people: Vec<Value> = people
        .into_iter()
        .map(|(email, how, joined, last_seen, days, session_hours, solo_hours, version, name, company, phone, downloaded, user_id)| {
            json!({
                // What they did in sessions, last 30 days (see `did` above).
                "did_last_30": did_by_person.remove(&user_id).unwrap_or_default(),
                // Everything the app counted them doing, added up.
                "app_actions_last_30": used_by_person.get(&user_id).copied().unwrap_or(0),
                "name": name,
                "company": company,
                "phone": phone,
                // The systems they downloaded I for (sign-in comes before a download).
                "downloaded": downloaded,
                "email": email,
                "signs_in_with": if how.is_empty() { "unknown".to_string() } else { how },
                "joined": joined,
                "last_seen": last_seen.unwrap_or_default(),
                "days_used_last_30": whole(days),
                "hours_in_sessions_last_30": tenth(session_hours),
                "hours_solo_last_30": tenth(solo_hours),
                "version": version.trim(),
            })
        })
        .collect();
    let said: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT strftime('%Y-%m-%d %H:%M', feedback.created_at), \
           CASE WHEN feedback.email != '' THEN feedback.email ELSE COALESCE((SELECT email FROM users WHERE id = feedback.user_id), '') END, \
           feedback.kind, feedback.text, feedback.app_version, feedback.os \
         FROM feedback WHERE feedback.kind != 'rating' ORDER BY feedback.id DESC LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    let said: Vec<Value> = said
        .into_iter()
        .map(|(when, from, kind, text, version, os)| json!({ "when": when, "from": from, "kind": kind, "text": text, "version": format!("{version} {os}").trim() }))
        .collect();

    Ok(json!({
        "as_of": sqlx::query_scalar::<_, String>("SELECT strftime('%Y-%m-%d %H:%M UTC', 'now')").fetch_one(pool).await?,
        "accounts": whole(one(pool, &format!("SELECT CAST(COUNT(*) AS REAL) FROM users WHERE {PEOPLE}")).await?),
        "waitlist": whole(one(pool, "SELECT CAST(COUNT(*) AS REAL) FROM waitlist").await?),
        "sessions_ever": whole(one(pool, "SELECT CAST(COUNT(*) AS REAL) FROM sessions").await?),
        "collisions_avoided_ever": whole(one(pool, "SELECT CAST(SUM(count) AS REAL) FROM conflict_daily WHERE kind IN ('divergence', 'lane_warning', 'agent_collision')").await?),
        "in_a_session_right_now": whole(one(pool, "SELECT CAST(COUNT(DISTINCT user_id) AS REAL) FROM session_stays WHERE left_at IS NULL").await?),
        "windows": windows,
        "came_back": { "active_the_week_before": whole(week_before), "of_them_active_this_week": whole(came_back) },
        "by_day": days,
        "connections_by_server_region": named(regions, "region", "connections"),
        "app_versions_last_30_days": named(versions, "version", "people"),
        "downloads_by_platform": named(platforms, "platform", "downloads"),
        "downloads_by_system": downloads_by_system,
        "recent_downloads": recent_downloads,
        "what_people_did_last_30_days": what_people_did,
        "what_people_use_in_the_app_last_30_days": what_people_use,
        "visitors_came_from_last_30_days": named(referrers, "site", "visits"),
        "pages_last_30_days": named(pages, "page", "views"),
        "people": people,
        "feedback": said,
        "how_is_it_going_last_30_days": {
            "good": whole(one(pool, "SELECT CAST(COUNT(*) AS REAL) FROM feedback WHERE kind = 'rating' AND text = 'good' AND date(created_at) >= date('now', '-29 days')").await?),
            "could_be_better": whole(one(pool, "SELECT CAST(COUNT(*) AS REAL) FROM feedback WHERE kind = 'rating' AND text = 'could be better' AND date(created_at) >= date('now', '-29 days')").await?),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn account(pool: &SqlitePool, id: &str) {
        sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES (?, ?, 'x', ?)")
            .bind(id)
            .bind(format!("{id}@example.com"))
            .bind(chrono::Utc::now())
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_download_needs_someone_signed_in_and_is_noted_under_their_name() {
        use axum::http::Method;
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        account(&pool, "ann").await;
        sqlx::query("UPDATE users SET name = 'Ann Lee' WHERE id = 'ann'").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions (id, name, owner_id, created_at, join_code) VALUES ('s1', 's', 'ann', 'now', 'K7QF3M'), ('s2', 'over', 'ann', 'now', 'ENDED1')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET ended_at = 'now' WHERE id = 's2'").execute(&pool).await.unwrap();
        let state = crate::test_state(pool.clone());
        let file = || Some("https://example.com/I.dmg".to_string());
        let with = |name: axum::http::HeaderName, value: String| {
            let mut headers = HeaderMap::new();
            headers.insert(name, value.parse().unwrap());
            headers
        };
        let browser = || with(header::ACCEPT, "text/html,application/xhtml+xml".to_string());
        let nobody = DownloadQuery::default;
        let went_to = |response: &Response| response.headers().get(header::LOCATION).map(|value| value.to_str().unwrap().to_string());
        let noted = || async { sqlx::query_as::<_, (Option<String>, String, String)>("SELECT user_id, platform, via FROM downloads ORDER BY id").fetch_all(&pool).await.unwrap() };

        // Nobody signed in: a browser is sent to sign in, a terminal is told to, and nothing is counted.
        let response = send_installer(&state, Method::GET, &browser(), "mac", &nobody(), file()).await;
        assert_eq!(went_to(&response).as_deref(), Some("/auth/signin?download=mac"));
        let response = send_installer(&state, Method::GET, &with(header::USER_AGENT, "curl/8.7.1".to_string()), "mac", &nobody(), file()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        // A look at the link, by anyone: the page, never the file.
        let response = send_installer(&state, Method::HEAD, &browser(), "mac", &nobody(), file()).await;
        assert_eq!(went_to(&response).as_deref(), Some("/download"));
        // The app's own sign-in is not a website pass, a made-up key opens nothing, and an ended session's code neither.
        let app_token = crate::auth::create_jwt("ann", &state.jwt_secret).unwrap();
        let response = send_installer(&state, Method::GET, &with(header::COOKIE, format!("i_account={app_token}")), "mac", &nobody(), file()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        for query in [DownloadQuery { key: Some("madeup".into()), join: None }, DownloadQuery { key: None, join: Some("ENDED1".into()) }, DownloadQuery { key: None, join: Some("NOSUCH".into()) }] {
            assert_eq!(send_installer(&state, Method::GET, &HeaderMap::new(), "mac", &query, file()).await.status(), StatusCode::UNAUTHORIZED);
        }
        assert!(noted().await.is_empty());

        // Signed in on the site: the file, under her name.
        let pass = crate::auth::create_site_pass("ann", &state.jwt_secret).unwrap();
        let signed_in = with(header::COOKIE, format!("other=1; i_account={pass}"));
        let response = send_installer(&state, Method::GET, &signed_in, "mac", &nobody(), file()).await;
        assert_eq!(went_to(&response).as_deref(), Some("https://example.com/I.dmg"));
        // Her install line, from a terminal: the same key every time.
        let key = install_key(&pool, "ann").await.unwrap();
        assert_eq!(install_key(&pool, "ann").await.as_deref(), Some(key.as_str()));
        let response = send_installer(&state, Method::GET, &HeaderMap::new(), "linux", &DownloadQuery { key: Some(key), join: None }, file()).await;
        assert_eq!(went_to(&response).as_deref(), Some("https://example.com/I.dmg"));
        // Someone invited to a live session: they sign in inside the app.
        let response = send_installer(&state, Method::GET, &HeaderMap::new(), "windows", &DownloadQuery { key: None, join: Some("k7qf3m".into()) }, file()).await;
        assert_eq!(went_to(&response).as_deref(), Some("https://example.com/I.dmg"));
        assert_eq!(
            noted().await,
            [(Some("ann".to_string()), "mac".to_string(), "site".to_string()), (Some("ann".to_string()), "linux".to_string(), "line".to_string()), (None, "windows".to_string(), "invite".to_string())]
        );
        // A system with no installer yet: the page, whoever asks.
        assert_eq!(went_to(&send_installer(&state, Method::GET, &signed_in, "mac", &nobody(), None).await).as_deref(), Some("/download"));

        // The owner hears who it was.
        let (_, text) = owner_note(&pool, "2000-01-01T00:00:00Z", [1, 1, 1]).await.unwrap().unwrap();
        assert!(text.contains("- Ann Lee, ann@example.com: Mac") && text.contains("- Ann Lee, ann@example.com: Linux") && text.contains("- invited by Ann Lee, session \"s\": Windows"), "{text}");
        assert!(!text.contains("no name on it"));
        // And the numbers page shows it beside her name.
        let numbers = numbers(&pool).await.unwrap();
        let ann = numbers["people"].as_array().unwrap().iter().find(|person| person["email"] == "ann@example.com").unwrap();
        assert_eq!(ann["name"], "Ann Lee");
        assert_eq!(ann["downloaded"], "linux, mac");
        // System by system, and the last ones first, the invited one with whose invite it was.
        let mac = numbers["downloads_by_system"].as_array().unwrap().iter().find(|row| row["system"] == "mac").unwrap();
        assert_eq!((mac["with_a_name"].as_i64(), mac["through_an_invite"].as_i64()), (Some(1), Some(0)));
        assert!(mac["fetched_from_github"].is_null(), "GitHub not asked yet");
        // GitHub's count stood at 40 when first looked at; then 3 more fetches,
        // one of them hers through the site... and a new release starts again from 2.
        sqlx::query("UPDATE downloads SET created_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 minute')").execute(&pool).await.unwrap();
        note_fetches(&pool, "mac", 40).await.unwrap();
        sqlx::query("UPDATE github_fetches SET since = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-2 minutes')").execute(&pool).await.unwrap();
        note_fetches(&pool, "mac", 43).await.unwrap();
        let after = super::numbers(&pool).await.unwrap();
        let mac = after["downloads_by_system"].as_array().unwrap().iter().find(|row| row["system"] == "mac").unwrap().clone();
        assert_eq!((mac["fetched_from_github"].as_i64(), mac["by_the_files_own_address"].as_i64()), (Some(3), Some(2)));
        note_fetches(&pool, "mac", 2).await.unwrap();
        let fetched: i64 = sqlx::query_scalar("SELECT fetched FROM github_fetches WHERE platform = 'mac'").fetch_one(&pool).await.unwrap();
        assert_eq!(fetched, 5);
        let latest = &numbers["recent_downloads"][0];
        assert_eq!(latest["who"], "someone invited by Ann Lee, session \"s\"");
        assert_eq!((latest["system"].as_str(), latest["how"].as_str()), (Some("windows"), Some("a session's invite")));
        assert_eq!(numbers["recent_downloads"][2]["who"], "Ann Lee, ann@example.com");
        assert!(text.contains("- invited by Ann Lee, session \"s\": Windows"), "{text}");
    }

    #[tokio::test]
    async fn what_the_app_says_was_done_is_added_up_by_name() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        account(&pool, "ann").await;
        account(&pool, "ben").await;
        let did = |pairs: &[(&str, u64)]| pairs.iter().map(|(name, times)| (name.to_string(), *times)).collect::<std::collections::HashMap<_, _>>();
        record_did(&pool, "ann", did(&[("asked_their_ai", 3), ("opened_a_terminal", 1), ("Robert'); DROP TABLE users;--", 9), ("", 4), ("zero_times", 0)])).await.unwrap();
        record_did(&pool, "ann", did(&[("asked_their_ai", 2)])).await.unwrap();
        record_did(&pool, "ben", did(&[("asked_their_ai", 50_000_000)])).await.unwrap();
        // Someone who isn't an account of ours counts for nothing.
        record_did(&pool, "nobody", did(&[("asked_their_ai", 7)])).await.unwrap();

        let numbers = numbers(&pool).await.unwrap();
        let used = numbers["what_people_use_in_the_app_last_30_days"].as_array().unwrap();
        assert_eq!(used.len(), 2, "names that aren't names are dropped: {used:?}");
        assert_eq!(used[0], json!({ "what": "asked their ai", "people": 2, "times": 5 + 10_000 }));
        assert_eq!(used[1], json!({ "what": "opened a terminal", "people": 1, "times": 1 }));
        let ann = numbers["people"].as_array().unwrap().iter().find(|person| person["email"] == "ann@example.com").unwrap();
        assert_eq!(ann["app_actions_last_30"], 6);
        assert_eq!(feature_name("saved_a_file"), Some("saved_a_file".to_string()));
        assert_eq!(feature_name("Saved A File"), None);
    }

    #[test]
    fn a_releases_files_are_read_as_github_lists_them() {
        let release = json!({ "tag_name": "v1.26.0", "assets": [
            { "name": "I-mac-arm64.dmg", "download_count": 133, "url": "https://api.github.com/repos/o/r/releases/assets/1", "browser_download_url": "https://github.com/o/r/releases/download/v1.26.0/I-mac-arm64.dmg" },
            { "name": "notes.txt", "download_count": 2, "url": "https://api.github.com/repos/o/r/releases/assets/2" },
            { "name": "half-uploaded.bin" },
        ]});
        assert_eq!(
            release_files(&release),
            [("I-mac-arm64.dmg".to_string(), 133, "https://api.github.com/repos/o/r/releases/assets/1".to_string()), ("notes.txt".to_string(), 2, "https://api.github.com/repos/o/r/releases/assets/2".to_string())]
        );
        assert!(release_files(&json!({ "message": "Not Found" })).is_empty());
    }

    #[tokio::test]
    async fn the_numbers_say_what_people_did_in_sessions() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        account(&pool, "ann").await;
        account(&pool, "ben").await;
        sqlx::query("INSERT INTO sessions (id, name, owner_id, created_at) VALUES ('s1', 's', 'ann', strftime('%Y-%m-%dT%H:%M:%SZ', 'now')), ('old', 'o', 'ann', '2020-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        arrived(&pool, "s1", "ann").await;
        arrived(&pool, "s1", "ben").await;
        for (sender, text) in [("ann", "hi"), ("ann", "there"), ("ben", "hello"), (crate::ws::AGENT_USER_ID, "from the team's AI")] {
            sqlx::query("INSERT INTO chat_messages (session_id, sender, text) VALUES ('s1', ?, ?)").bind(sender).bind(text).execute(&pool).await.unwrap();
        }
        for (path, who, origin) in [("a.rs", "ann", Some("share")), ("b.rs", "ann", Some("share")), ("a.rs", "ben", Some("human")), ("c.rs", "ben", Some("agent")), ("a.rs", "live", Some("live"))] {
            crate::history::record(&pool, "s1", path, "", &format!("{path} by {who}\n"), None, who, origin).await.unwrap();
        }
        sqlx::query("INSERT INTO agent_runs (session_id, user_id, run_id, agent, goal, status, files, summary, reviews, started_at, updated_at) VALUES ('s1', 'ben', 'r1', 'I-mode', 'g', 'done', '[]', NULL, '[]', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), '')")
            .execute(&pool)
            .await
            .unwrap();

        let numbers = numbers(&pool).await.unwrap();
        let did = |what: &str| {
            let row = numbers["what_people_did_last_30_days"].as_array().unwrap().iter().find(|row| row["what"] == what).unwrap().clone();
            (row["people"].as_i64().unwrap(), row["times"].as_i64().unwrap())
        };
        assert_eq!(did("Started a session"), (1, 1), "the one from 2020 is too old to count");
        assert_eq!(did("Joined a session"), (2, 2));
        assert_eq!(did("Sent a message"), (2, 3), "the team's AI is not a person");
        assert_eq!(did("Shared files with the team"), (1, 2));
        assert_eq!(did("Saved a change of their own"), (1, 1));
        assert_eq!(did("Had their AI change a file"), (1, 1));
        assert_eq!(did("Set their AI on a task"), (1, 1));
        let person = |email: &str| numbers["people"].as_array().unwrap().iter().find(|person| person["email"] == email).unwrap()["did_last_30"].clone();
        assert_eq!(person("ann@example.com"), json!({ "sessions_started": 1, "sessions_joined": 1, "messages": 2, "files_shared": 2 }));
        assert_eq!(person("ben@example.com"), json!({ "sessions_joined": 1, "messages": 1, "own_changes": 1, "ai_changes": 1, "ai_runs": 1 }));
    }

    #[tokio::test]
    async fn the_numbers_add_up_from_what_was_stored() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        // A new database may come with accounts of its own.
        let before = numbers(&pool).await.unwrap();
        let (had, had_today) = (before["accounts"].as_i64().unwrap(), before["windows"]["today"]["new_accounts"].as_i64().unwrap());
        for id in ["ann", "ben", "cy"] {
            account(&pool, id).await;
        }
        // Ann opens the app and works alone; a beat can't claim more than its share.
        record_ping(&pool, "ann", 1, 0, "1.26.0", "macos").await.unwrap();
        record_ping(&pool, "ann", 0, 10, "1.26.0", "macos").await.unwrap();
        record_ping(&pool, "ann", 0, 10, "", "").await.unwrap();
        // Ann and Ben are in one session together; Ben also sits alone in another.
        let ann = arrived(&pool, "s1", "ann").await;
        let ben = arrived(&pool, "s1", "ben").await;
        let alone = arrived(&pool, "s2", "ben").await;
        left(&pool, ann).await;
        left(&pool, alone).await;
        // Ben's first stay began an hour ago and is still open. (In the first
        // hour of a day, as long ago as today allows: the numbers go by the
        // day a stay began, and this test once failed between midnight and
        // one in the morning, UTC.)
        let minutes: i64 = sqlx::query_scalar("SELECT MIN(60, CAST((julianday('now') - julianday(date('now'))) * 1440 AS INTEGER))")
            .fetch_one(&pool)
            .await
            .unwrap();
        let hour = (minutes as f64 / 6.0).round() / 10.0;
        sqlx::query(&format!("UPDATE session_stays SET joined_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-{minutes} minutes') WHERE id = ?"))
            .bind(ben.unwrap())
            .execute(&pool)
            .await
            .unwrap();

        let numbers = numbers(&pool).await.unwrap();
        assert_eq!(numbers["accounts"], had + 3);
        assert_eq!(numbers["in_a_session_right_now"], 1);
        let today = &numbers["windows"]["today"];
        assert_eq!(today["active_people"], 2, "Cy signed up and never opened it");
        assert_eq!(today["new_accounts"], had_today + 3);
        assert_eq!(today["people_in_sessions"], 2);
        assert_eq!(today["sessions_used"], 2);
        assert_eq!(today["sessions_with_two_or_more_people"], 1);
        assert_eq!(today["connections_carried"], 3);
        assert_eq!(today["hours_in_sessions"], hour);
        assert_eq!(today["hours_solo"], 0.3);
        assert_eq!(numbers["by_day"].as_array().unwrap().len(), 30);
        assert_eq!(numbers["by_day"][0]["active_people"], 2);
        assert_eq!(numbers["app_versions_last_30_days"][0]["version"], "1.26.0 macos");
        assert_eq!(numbers["connections_by_server_region"][0]["connections"], 3);

        // Each account, as the owner sees it.
        signed_in_with(&pool, "ann", "github").await;
        signed_in_with(&pool, "ann", "google").await;
        let numbers = super::numbers(&pool).await.unwrap();
        let person = |email: &str| numbers["people"].as_array().unwrap().iter().find(|person| person["email"] == email).unwrap().clone();
        assert_eq!(person("ann@example.com")["signs_in_with"], "github", "the first way known is kept");
        assert_eq!(person("ann@example.com")["days_used_last_30"], 1);
        assert_eq!(person("ann@example.com")["hours_solo_last_30"], 0.3);
        assert_eq!(person("ann@example.com")["version"], "1.26.0 macos");
        assert_eq!(person("ben@example.com")["hours_in_sessions_last_30"], hour);
        assert_eq!(person("cy@example.com")["last_seen"], "");
        assert_ne!(person("ben@example.com")["last_seen"], "");
        assert!(!numbers["people"].as_array().unwrap().iter().any(|person| person["email"].as_str().unwrap().ends_with("@blueprint.invalid")));

        // The note to the owner: nothing when nothing is new, otherwise one
        // email with all of it.
        assert_eq!(owner_note(&pool, "2999-01-01T00:00:00Z", [0, 0, 0]).await.unwrap(), None);
        sqlx::query("INSERT INTO feedback (created_at, user_id, kind, text) VALUES (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), 'ann', 'idea', 'A dark\n  theme please')")
            .execute(&pool)
            .await
            .unwrap();
        let (subject, text) = owner_note(&pool, "2000-01-01T00:00:00Z", [2, 0, 1]).await.unwrap().unwrap();
        assert!(subject.starts_with("I: 3 downloads, ") && subject.ends_with("1 message from a user"), "{subject}");
        assert!(text.contains("Downloads: 3 (Mac 2, Linux 1)"));
        assert!(text.contains("- ann@example.com (signed in with github)") && text.contains("- cy@example.com\n"));
        assert!(text.contains("- ann@example.com (idea): A dark theme please"));
        assert!(!text.contains("blueprint.invalid"));

        // A restart ends whatever was left open.
        end_stays_left_open(&pool).await;
        assert_eq!(super::numbers(&pool).await.unwrap()["in_a_session_right_now"], 0);
    }

    #[test]
    fn only_pages_people_read_are_counted() {
        assert!(is_page("/") && is_page("") && is_page("/download") && is_page("/docs/chat"));
        assert!(!is_page("/logo.png") && !is_page("/docs/img/a.png") && !is_page("/docs/search.json") && !is_page("/robots.txt"));
        assert!(looks_automated("Googlebot/2.1") && looks_automated("curl/8.7") && looks_automated(""));
        assert!(!looks_automated("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Safari/605.1.15"));
        assert_eq!(referrer_host("https://news.ycombinator.com/item?id=1").as_deref(), Some("news.ycombinator.com"));
        assert_eq!(referrer_host("https://www.google.com/").as_deref(), Some("google.com"));
        assert_eq!(referrer_host("https://i-ide.dev/docs"), None);
        assert_eq!(referrer_host("not a link"), None);
        // The same visitor is one mark on one day and another the next.
        let mark = visitor_mark("s", "2026-12-11", "203.0.113.7", "Safari");
        assert_eq!(mark, visitor_mark("s", "2026-12-11", "203.0.113.7", "Safari"));
        assert_ne!(mark, visitor_mark("s", "2026-12-12", "203.0.113.7", "Safari"));
        assert!(!mark.contains("203"));
        assert!(same_key("abcdefghijklmnop", "abcdefghijklmnop") && !same_key("abcdefghijklmnoq", "abcdefghijklmnop") && !same_key("abc", "abcdefghijklmnop"));
    }
}
