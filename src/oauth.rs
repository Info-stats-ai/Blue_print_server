//! Phase 8 — desktop-loopback OAuth (GitHub + Google), replacing in-panel
//! email/password as the primary sign-in path.
//!
//! Flow: the IDE generates a one-time RSA keypair, opens the user's real
//! browser to `GET /auth/{provider}?redirect_port=PORT&public_key=...`,
//! where `PORT` is a one-shot local HTTP server the IDE just bound. This
//! handler redirects to the provider's consent screen; the provider calls
//! back to `GET /auth/{provider}/callback`, which exchanges the code, looks
//! up (or creates) a user by the provider's verified email, issues our own
//! JWT via `auth::create_jwt`, mints a short single-use opaque exchange
//! code for it (`ExchangeState`), encrypts *that* code with the IDE's
//! public key, and 302s to
//! `http://localhost:{redirect_port}/?encrypted_code=...`. The IDE decrypts
//! the code locally with its private key (which never left its own
//! process) and makes a second, ordinary authenticated call —
//! `POST /auth/exchange`, over normal HTTPS, not through the loopback at
//! all — to trade it for the real token.
//!
//! Why two hops instead of putting the JWT straight in the redirect: a
//! local process that raced to bind `redirect_port` before the IDE did, or
//! that fires its own forged request at an already-bound listener, used to
//! be able to hand the IDE a value of its own choosing (a real local-
//! impersonation risk, not a network one — the CSRF `state` check already
//! stopped a remote attacker from driving the OAuth exchange itself). Now
//! the only thing that ever crosses that racy channel is RSA-OAEP
//! ciphertext of a 64-char opaque code, decryptable only by whichever
//! process holds the matching private key — generated fresh per login
//! attempt, held only in that one IDE process's memory. A local attacker
//! who wins the race just gets ciphertext they can't open; the real JWT
//! only ever travels over the follow-up authenticated HTTPS call the IDE
//! itself initiates. This mirrors Zed's own desktop-loopback sign-in
//! (`crates/client/src/client.rs`, `rpc::auth`) exactly, reusing that same
//! `rpc::auth` keypair/encrypt/decrypt code rather than a second
//! hand-rolled implementation of it.
//!
//! Backward compatible: a caller that omits `public_key` gets the old
//! direct `?token=...&user_id=...` redirect — nothing here requires every
//! caller to have updated at once.
//!
//! Dormant until configured: every handler checks its provider's client
//! id/secret and `PUBLIC_BASE_URL` via env first and returns a clear error
//! instead of building a malformed request — the same degrade-not-crash
//! pattern `agent.rs` already uses for a missing `ANTHROPIC_API_KEY`. A
//! deployment that hasn't registered OAuth apps yet just can't serve these
//! routes; email/password keeps working regardless.
//!
//! Required env vars (set on whichever host runs this server, e.g. Railway):
//! `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, `GOOGLE_CLIENT_ID`,
//! `GOOGLE_CLIENT_SECRET`, `PUBLIC_BASE_URL` (this server's own public URL,
//! used to build the OAuth callback redirect_uri registered with each
//! provider).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::extract::{Path, Query, State};
use axum::response::Redirect;
use axum::Json;
use chrono::Utc;
use rpc::auth::{EncryptionFormat, PublicKey, random_token};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::AppState;
use crate::auth::create_jwt;
use crate::errors::AppError;
use crate::models::AuthResponse;

// How long a CSRF nonce stays valid between redirecting to the provider and
// the provider calling back — generous for a human completing a login
// screen, short enough that an abandoned login can't be replayed much later.
const STATE_TTL: Duration = Duration::from_secs(300);

// How long a minted exchange code stays redeemable — just long enough for
// the IDE's own loopback listener to receive the redirect, decrypt it, and
// immediately fire the follow-up `/auth/exchange` call. Generous would
// defeat the point: the whole reason this is short-lived and single-use is
// so a leaked/logged code (server access logs, a proxy, browser history on
// the *provider's* side) stops being worth anything almost immediately.
const EXCHANGE_TTL: Duration = Duration::from_secs(60);
/// How long a new account has to fill in its profile before the sign-in is
/// dropped: as long as the app waits for the browser.
const PROFILE_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    Github,
    Google,
}

impl Provider {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "github" => Some(Self::Github),
            "google" => Some(Self::Google),
            _ => None,
        }
    }

    fn slug(&self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Google => "google",
        }
    }

    fn client_id_env(&self) -> &'static str {
        match self {
            Self::Github => "GITHUB_CLIENT_ID",
            Self::Google => "GOOGLE_CLIENT_ID",
        }
    }

    fn client_secret_env(&self) -> &'static str {
        match self {
            Self::Github => "GITHUB_CLIENT_SECRET",
            Self::Google => "GOOGLE_CLIENT_SECRET",
        }
    }

    fn authorize_url(&self) -> &'static str {
        match self {
            Self::Github => "https://github.com/login/oauth/authorize",
            Self::Google => "https://accounts.google.com/o/oauth2/v2/auth",
        }
    }

    fn token_url(&self) -> &'static str {
        match self {
            Self::Github => "https://github.com/login/oauth/access_token",
            Self::Google => "https://oauth2.googleapis.com/token",
        }
    }

    fn scope(&self) -> &'static str {
        match self {
            Self::Github => "read:user user:email",
            Self::Google => "openid email profile",
        }
    }
}

/// Where a sign-in ends up once the provider has said who it is.
#[derive(Clone, Debug, PartialEq)]
enum Destination {
    /// The app on the person's own computer, listening on `port`.
    /// `public_key` is absent for a caller that hasn't adopted the
    /// encrypted-exchange flow yet: `back_to_the_app` falls back to the old
    /// direct-token redirect in that case. See this module's doc comment
    /// for why present means encrypted.
    App { port: u16, public_key: Option<String> },
    /// The website, in the same browser: it is signed in there, and the
    /// download of `platform` starts ("" starts none). Never an address
    /// from the request, so a link can't send a signed-in browser elsewhere.
    Site { platform: &'static str },
}

struct PendingAuth {
    destination: Destination,
    provider: Provider,
    created_at: Instant,
}

/// The CSRF-nonce -> pending-login map, keyed by a random token embedded as
/// the OAuth `state` parameter. Exists specifically so a malicious page
/// can't forge a callback that redirects a freshly-issued token to a
/// `redirect_port` of its own choosing — `consume` only accepts a state
/// value this server itself issued, for the same provider, within
/// `STATE_TTL`.
#[derive(Clone, Default)]
pub struct OAuthState {
    pending: Arc<RwLock<HashMap<String, PendingAuth>>>,
}

impl OAuthState {
    pub fn new() -> Self {
        Self::default()
    }

    async fn issue(&self, provider: Provider, destination: Destination) -> String {
        let mut pending = self.pending.write().await;
        // Opportunistic cleanup on every issue, so an map of abandoned
        // logins can't grow without bound — there's no separate sweep task
        // for this, unlike the session Hub, since login attempts are rare
        // enough that piggybacking here is sufficient.
        pending.retain(|_, entry| entry.created_at.elapsed() < STATE_TTL);
        let token = Uuid::new_v4().to_string();
        pending.insert(
            token.clone(),
            PendingAuth {
                destination,
                provider,
                created_at: Instant::now(),
            },
        );
        token
    }

    async fn consume(&self, state: &str, provider: Provider) -> Option<Destination> {
        let mut pending = self.pending.write().await;
        // Only removes the entry on an actual match — a mismatched provider
        // or a lookup against someone else's state must not burn a token
        // that's still valid for its real callback, which an unconditional
        // `remove` would do even on a rejected lookup.
        let matches = pending.get(state).is_some_and(|entry| {
            entry.provider == provider && entry.created_at.elapsed() < STATE_TTL
        });
        if !matches {
            return None;
        }
        pending.remove(state).map(|entry| entry.destination)
    }
}

struct PendingExchange {
    user_id: String,
    token: String,
    created_at: Instant,
}

/// Single-use, short-lived opaque-code -> (user_id, token) store. The code
/// is what actually crosses the racy local loopback redirect (encrypted);
/// the real JWT only ever leaves this map via the authenticated
/// `POST /auth/exchange` call the IDE makes right after decrypting it. See
/// this module's doc comment for the full reasoning.
#[derive(Clone, Default)]
pub struct ExchangeState {
    pending: Arc<RwLock<HashMap<String, PendingExchange>>>,
    // Sign-ins that stopped at the profile page: the account is real and
    // its token made, but the app hears nothing until the form is sent.
    profiles: Arc<RwLock<HashMap<String, PendingProfile>>>,
}

/// A finished sign-in waiting on the profile page.
#[derive(Clone)]
struct PendingProfile {
    user_id: String,
    token: String,
    destination: Destination,
    email: String,
    name: String,
    created_at: Instant,
}

impl ExchangeState {
    pub fn new() -> Self {
        Self::default()
    }

    async fn issue(&self, user_id: String, token: String) -> String {
        let mut pending = self.pending.write().await;
        pending.retain(|_, entry| entry.created_at.elapsed() < EXCHANGE_TTL);
        let code = random_token();
        pending.insert(
            code.clone(),
            PendingExchange {
                user_id,
                token,
                created_at: Instant::now(),
            },
        );
        code
    }

    async fn consume(&self, code: &str) -> Option<(String, String)> {
        let mut pending = self.pending.write().await;
        let entry = pending.remove(code)?;
        if entry.created_at.elapsed() >= EXCHANGE_TTL {
            return None;
        }
        Some((entry.user_id, entry.token))
    }

    /// Parks a sign-in at the profile page and returns the ticket its form
    /// carries.
    async fn hold_for_profile(&self, profile: PendingProfile) -> String {
        let mut profiles = self.profiles.write().await;
        profiles.retain(|_, entry| entry.created_at.elapsed() < PROFILE_TTL);
        let ticket = random_token();
        profiles.insert(ticket.clone(), profile);
        ticket
    }

    /// The sign-in a ticket stands for, left in place: the form may come
    /// back with a mistake to fix.
    async fn waiting_for_profile(&self, ticket: &str) -> Option<PendingProfile> {
        let profiles = self.profiles.read().await;
        profiles.get(ticket).filter(|entry| entry.created_at.elapsed() < PROFILE_TTL).cloned()
    }

    async fn profile_done(&self, ticket: &str) {
        self.profiles.write().await.remove(ticket);
    }
}

// These three return `anyhow::Result` (not `AppError`) because they're
// shared by both axum handlers below (which map the error into an
// `AppError` themselves) and `fetch_verified_email`/`complete_login`, which
// are plain async functions returning `anyhow::Result` — `AppError` has no
// `std::error::Error` impl, so it can't convert into `anyhow::Error` via
// `?` the way every other error type here does.
fn callback_url(provider: Provider) -> anyhow::Result<String> {
    let base = std::env::var("PUBLIC_BASE_URL").context("PUBLIC_BASE_URL is not set")?;
    Ok(format!(
        "{}/auth/{}/callback",
        base.trim_end_matches('/'),
        provider.slug()
    ))
}

fn require_client_id(provider: Provider) -> anyhow::Result<String> {
    std::env::var(provider.client_id_env())
        .with_context(|| format!("{} is not set", provider.client_id_env()))
}

fn require_client_secret(provider: Provider) -> anyhow::Result<String> {
    std::env::var(provider.client_secret_env())
        .with_context(|| format!("{} is not set", provider.client_secret_env()))
}

#[derive(Debug, Deserialize)]
pub struct StartQuery {
    // From the app: the port it listens on. Absent when the sign-in was
    // started on the website, for a download.
    pub redirect_port: Option<u16>,
    // Base64url-encoded DER public key (`String::try_from(rpc::auth::PublicKey)`).
    // Absent falls back to the old unencrypted redirect — see this module's
    // doc comment.
    pub public_key: Option<String>,
    // From the website: the system whose download follows the sign-in.
    pub download: Option<String>,
}

/// `GET /auth/{provider}?redirect_port=PORT&public_key=...` (from the app)
/// or `?download=mac` (from the website) — redirects the browser to the
/// provider's consent screen.
pub async fn start(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(query): Query<StartQuery>,
) -> Result<Redirect, AppError> {
    let provider = Provider::parse(&provider)
        .ok_or_else(|| AppError::BadRequest(format!("unknown oauth provider: {provider}")))?;
    let client_id =
        require_client_id(provider).map_err(|error| AppError::Internal(error.to_string()))?;
    let redirect_uri =
        callback_url(provider).map_err(|error| AppError::Internal(error.to_string()))?;
    let destination = match query.redirect_port {
        Some(port) => Destination::App { port, public_key: query.public_key },
        None => Destination::Site { platform: crate::site::download_platform(query.download.as_deref()) },
    };
    let oauth_state = state.oauth.issue(provider, destination).await;

    let url = format!(
        "{}?client_id={}&redirect_uri={}&scope={}&state={}&response_type=code",
        provider.authorize_url(),
        urlencoding::encode(&client_id),
        urlencoding::encode(&redirect_uri),
        urlencoding::encode(provider.scope()),
        urlencoding::encode(&oauth_state),
    );
    Ok(Redirect::to(&url))
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: String,
    pub error: Option<String>,
}

/// `GET /auth/{provider}/callback` — exchanges `code` for an access token,
/// resolves the user's verified email from the provider, finds-or-creates a
/// `users` row for it, issues our JWT, and redirects to the IDE's loopback
/// listener with it. Every failure path redirects back to that same
/// loopback port with an `error` query param instead of rendering a raw
/// error page server-side, since nobody but the IDE's one-shot listener
/// will ever see this response — there's no UI here to show an error in.
pub async fn callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> Result<axum::response::Response, AppError> {
    use axum::response::IntoResponse as _;
    let provider = Provider::parse(&provider)
        .ok_or_else(|| AppError::BadRequest(format!("unknown oauth provider: {provider}")))?;
    let Some(destination) = state.oauth.consume(&query.state, provider).await else {
        return Err(AppError::BadRequest(
            "invalid or expired oauth state".into(),
        ));
    };

    let result = complete_login(&state, provider, query).await;
    let login = match result {
        Ok(login) => login,
        Err(error) => {
            return Ok(match destination {
                Destination::App { port, .. } => {
                    Redirect::to(&format!("http://localhost:{port}/?error={}", urlencoding::encode(&error.to_string()))).into_response()
                }
                // On the website there is a page to say it on.
                Destination::Site { .. } => {
                    eprintln!("oauth: a website sign-in failed: {error:#}");
                    crate::site::signin_expired_page()
                }
            });
        }
    };

    // An account with no name yet is new to us: ask who they are before the
    // app (or the download) hears back. One that answered before goes
    // straight through.
    let known: Option<(String,)> = sqlx::query_as("SELECT name FROM users WHERE id = ?").bind(&login.user_id).fetch_optional(&state.pool).await.unwrap_or(None);
    if known.is_none_or(|(name,)| name.trim().is_empty()) {
        let ticket = state
            .exchange
            .hold_for_profile(PendingProfile {
                user_id: login.user_id,
                token: login.token,
                destination,
                email: login.email,
                name: login.name.unwrap_or_default(),
                created_at: Instant::now(),
            })
            .await;
        return Ok(Redirect::to(&format!("/auth/profile?ticket={ticket}")).into_response());
    }
    Ok(match destination {
        Destination::App { port, public_key } => Redirect::to(&back_to_the_app(&state, port, public_key, login.user_id, login.token).await).into_response(),
        Destination::Site { platform } => {
            let pass = crate::auth::create_site_pass(&login.user_id, &state.jwt_secret)?;
            ([(axum::http::header::SET_COOKIE, crate::site::site_cookie(&pass))], Redirect::to(&crate::site::after_site_sign_in(platform))).into_response()
        }
    })
}

/// The address on the person's own computer that hands the sign-in to the
/// app, or tells it what went wrong.
async fn back_to_the_app(state: &AppState, redirect_port: u16, public_key: Option<String>, user_id: String, token: String) -> String {
    let Some(public_key_str) = public_key else {
        // Caller never asked for encryption — old direct-token redirect.
        return format!(
            "http://localhost:{redirect_port}/?token={}&user_id={}",
            urlencoding::encode(&token),
            urlencoding::encode(&user_id),
        );
    };

    // New, secure path: mint a short-lived single-use code for this
    // (user_id, token), encrypt *that* with the IDE's public key, and send
    // only the ciphertext across the loopback — see this module's doc
    // comment. A malformed/unparseable public_key is an error redirect, not
    // a silent downgrade to the plaintext path: a client that asked for
    // encryption should never silently not get it.
    let public_key = match PublicKey::try_from(public_key_str) {
        Ok(key) => key,
        Err(error) => {
            return format!(
                "http://localhost:{redirect_port}/?error={}",
                urlencoding::encode(&format!("invalid public_key: {error}"))
            );
        }
    };
    let code = state.exchange.issue(user_id, token).await;
    match public_key.encrypt_string(&code, EncryptionFormat::V1) {
        Ok(encrypted) => format!("http://localhost:{redirect_port}/?encrypted_code={}", urlencoding::encode(&encrypted)),
        Err(error) => format!(
            "http://localhost:{redirect_port}/?error={}",
            urlencoding::encode(&format!("failed to encrypt exchange code: {error}"))
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProfileQuery {
    pub ticket: String,
}

/// `GET /auth/profile?ticket=...`: the form a new account fills in between
/// choosing GitHub or Google and landing back in the app.
pub async fn profile_page(State(state): State<AppState>, Query(query): Query<ProfileQuery>) -> axum::response::Response {
    match state.exchange.waiting_for_profile(&query.ticket).await {
        Some(waiting) => crate::site::profile_page(&query.ticket, &waiting.email, &waiting.name, "", "", ""),
        None => crate::site::signin_expired_page(),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProfileForm {
    pub ticket: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub company: String,
}

/// A phone number as typed, kept if it could be one: digits with the usual
/// punctuation, seven to fifteen digits in all. Empty is fine, it's optional.
fn phone_as_given(phone: &str) -> Result<String, ()> {
    let phone = phone.trim();
    if phone.is_empty() {
        return Ok(String::new());
    }
    let digits = phone.chars().filter(char::is_ascii_digit).count();
    let plain = phone.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | ' ' | '.'));
    if plain && (7..=15).contains(&digits) && phone.len() <= 24 { Ok(phone.to_string()) } else { Err(()) }
}

fn one_line(text: &str, most: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(most).collect()
}

/// `POST /auth/profile`: saves who the new account is, then sends the
/// browser on to the app as the callback would have.
pub async fn save_profile(State(state): State<AppState>, axum::Form(form): axum::Form<ProfileForm>) -> axum::response::Response {
    let Some(waiting) = state.exchange.waiting_for_profile(&form.ticket).await else {
        return crate::site::signin_expired_page();
    };
    let name = one_line(&form.name, 80);
    let company = one_line(&form.company, 80);
    let again = |problem: &str| crate::site::profile_page(&form.ticket, &waiting.email, &name, form.phone.trim(), &company, problem);
    if name.is_empty() {
        return again("Please add your name.");
    }
    let Ok(phone) = phone_as_given(&form.phone) else {
        return again("That phone number doesn't look right. Use digits, like +1 555 010 0100, or leave it empty.");
    };
    if let Err(error) = sqlx::query("UPDATE users SET name = ?, phone = ?, company = ? WHERE id = ?").bind(&name).bind(&phone).bind(&company).bind(&waiting.user_id).execute(&state.pool).await {
        eprintln!("profile: couldn't save: {error}");
        return again("We couldn't save that just now. Please try again.");
    }
    state.exchange.profile_done(&form.ticket).await;
    match waiting.destination {
        Destination::App { port, public_key } => {
            let onward = back_to_the_app(&state, port, public_key, waiting.user_id, waiting.token).await;
            crate::site::signed_in_page(Some(&onward))
        }
        Destination::Site { platform } => {
            let Ok(pass) = crate::auth::create_site_pass(&waiting.user_id, &state.jwt_secret) else {
                return crate::site::signin_expired_page();
            };
            let mut page = crate::site::signed_in_page(Some(&crate::site::after_site_sign_in(platform)));
            if let Ok(cookie) = axum::http::HeaderValue::from_str(&crate::site::site_cookie(&pass)) {
                page.headers_mut().insert(axum::http::header::SET_COOKIE, cookie);
            }
            page
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ExchangeRequest {
    pub code: String,
}

/// `POST /auth/exchange` — trades a short-lived single-use code (decrypted
/// locally by the IDE from the encrypted OAuth callback redirect) for the
/// real token, over an ordinary authenticated HTTPS call instead of the
/// racy local loopback. See this module's doc comment for why this hop
/// exists at all.
pub async fn exchange(
    State(state): State<AppState>,
    Json(payload): Json<ExchangeRequest>,
) -> Result<Json<AuthResponse>, AppError> {
    let Some((user_id, token)) = state.exchange.consume(&payload.code).await else {
        return Err(AppError::BadRequest(
            "invalid or expired exchange code".into(),
        ));
    };
    Ok(Json(AuthResponse { token, user_id }))
}

/// A sign-in that worked: the account, its token, and what the provider
/// says about the person.
struct Login {
    user_id: String,
    token: String,
    email: String,
    name: Option<String>,
}

async fn complete_login(
    state: &AppState,
    provider: Provider,
    query: CallbackQuery,
) -> anyhow::Result<Login> {
    if let Some(error) = query.error {
        anyhow::bail!("{provider:?} declined: {error}");
    }
    let code = query
        .code
        .ok_or_else(|| anyhow::anyhow!("missing authorization code"))?;
    let (email, name) = fetch_verified_email(&state.http_client, provider, &code).await?;
    let user_id = find_or_create_user(state, &email).await?;
    crate::usage::signed_in_with(&state.pool, &user_id, if provider == Provider::Github { "github" } else { "google" }).await;
    let token =
        create_jwt(&user_id, &state.jwt_secret).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    Ok(Login { user_id, token, email, name })
}

/// Exchanges `code` for an access token, then calls the provider's own
/// userinfo endpoint with it to get a verified email — never trusts an
/// unverified or client-supplied email, since the whole point of OAuth here
/// is that the *provider* vouches for the identity.
///
/// Also returns the name the provider has for the person, when it has one:
/// only a suggestion for the profile form, never an identity.
async fn fetch_verified_email(client: &reqwest::Client, provider: Provider, code: &str) -> anyhow::Result<(String, Option<String>)> {
    let client_id = require_client_id(provider)?;
    let client_secret = require_client_secret(provider)?;
    let redirect_uri = callback_url(provider)?;

    let token_response = client
        .post(provider.token_url())
        .header("accept", "application/json")
        .form(&[
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("code", code),
            ("redirect_uri", redirect_uri.as_str()),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let access_token = token_response
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("token exchange response had no access_token"))?;

    match provider {
        Provider::Github => {
            let email = fetch_github_email(client, access_token).await?;
            Ok((email, fetch_github_name(client, access_token).await))
        }
        Provider::Google => fetch_google_email(client, access_token).await,
    }
}

async fn fetch_github_email(
    client: &reqwest::Client,
    access_token: &str,
) -> anyhow::Result<String> {
    // GitHub's `/user` endpoint omits email when the account's email is
    // private, which is common — `/user/emails` is the only endpoint
    // guaranteed to return it (given the `user:email` scope requested in
    // `Provider::scope`), each entry marked verified/primary or not.
    #[derive(Deserialize)]
    struct GithubEmail {
        email: String,
        primary: bool,
        verified: bool,
    }

    let emails: Vec<GithubEmail> = client
        .get("https://api.github.com/user/emails")
        .header("authorization", format!("Bearer {access_token}"))
        .header("user-agent", "i-ide-blueprint-server")
        .header("accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    emails
        .into_iter()
        .find(|email| email.primary && email.verified)
        .map(|email| email.email)
        .ok_or_else(|| anyhow::anyhow!("GitHub account has no verified primary email"))
}

/// The name on the GitHub profile, if the person set one. A failure here
/// only means an empty box on the profile form.
async fn fetch_github_name(client: &reqwest::Client, access_token: &str) -> Option<String> {
    let user: Value = client
        .get("https://api.github.com/user")
        .header("authorization", format!("Bearer {access_token}"))
        .header("user-agent", "i-ide-blueprint-server")
        .header("accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    user.get("name").and_then(Value::as_str).map(str::trim).filter(|name| !name.is_empty()).map(str::to_string)
}

async fn fetch_google_email(
    client: &reqwest::Client,
    access_token: &str,
) -> anyhow::Result<(String, Option<String>)> {
    #[derive(Deserialize)]
    struct GoogleUserInfo {
        email: String,
        email_verified: bool,
        name: Option<String>,
    }

    let info: GoogleUserInfo = client
        .get("https://www.googleapis.com/oauth2/v3/userinfo")
        .header("authorization", format!("Bearer {access_token}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    if !info.email_verified {
        anyhow::bail!("Google account email is not verified");
    }
    Ok((info.email, info.name.map(|name| name.trim().to_string()).filter(|name| !name.is_empty())))
}

/// Looks up a user by email, creating one if this is their first OAuth
/// login. The created row's `password_hash` is an unusable random value —
/// not a security feature on its own, just guaranteeing an OAuth-only
/// account can never coincidentally match a real bcrypt hash and can never
/// be logged into via the password endpoint, since no password produces it.
async fn find_or_create_user(state: &AppState, email: &str) -> anyhow::Result<String> {
    if let Some((id,)) = sqlx::query_as::<_, (String,)>("SELECT id FROM users WHERE email = ?")
        .bind(email)
        .fetch_optional(&state.pool)
        .await?
    {
        return Ok(id);
    }

    let id = Uuid::new_v4().to_string();
    let unusable_password_hash = format!("oauth:{}", Uuid::new_v4());
    let now = Utc::now();
    sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(email)
        .bind(&unusable_password_hash)
        .bind(now)
        .execute(&state.pool)
        .await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phone_number_is_optional_but_must_look_like_one() {
        assert_eq!(phone_as_given("  "), Ok(String::new()));
        assert_eq!(phone_as_given(" +1 (555) 010-0100 "), Ok("+1 (555) 010-0100".to_string()));
        assert_eq!(phone_as_given("5550100"), Ok("5550100".to_string()));
        assert!(phone_as_given("12345").is_err(), "too short");
        assert!(phone_as_given("call me").is_err());
        assert!(phone_as_given("+1 555 010 0100 ext. 12345678").is_err(), "too long");
        assert_eq!(one_line("  Ada \n  Lovelace ", 80), "Ada Lovelace");
        assert_eq!(one_line("abcdef", 3), "abc");
    }

    #[tokio::test]
    async fn a_sign_in_waits_at_the_profile_page_until_it_is_done() {
        let state = ExchangeState::new();
        let ticket = state
            .hold_for_profile(PendingProfile {
                user_id: "u1".into(),
                token: "t".into(),
                destination: Destination::App { port: 4242, public_key: None },
                email: "a@b.co".into(),
                name: "Ada".into(),
                created_at: Instant::now(),
            })
            .await;
        // The form can come back more than once before it is right.
        assert_eq!(state.waiting_for_profile(&ticket).await.map(|waiting| waiting.email), Some("a@b.co".to_string()));
        assert!(state.waiting_for_profile(&ticket).await.is_some());
        assert!(state.waiting_for_profile("someone-elses").await.is_none());
        state.profile_done(&ticket).await;
        assert!(state.waiting_for_profile(&ticket).await.is_none());
    }

    #[tokio::test]
    async fn a_new_account_tells_us_who_it_is_then_reaches_the_app() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let state = crate::test_state(pool.clone());
        let user_id = find_or_create_user(&state, "ada@example.com").await.unwrap();
        let ticket = state
            .exchange
            .hold_for_profile(PendingProfile {
                user_id: user_id.clone(),
                token: "the-token".into(),
                destination: Destination::App { port: 4242, public_key: None },
                email: "ada@example.com".into(),
                name: String::new(),
                created_at: Instant::now(),
            })
            .await;
        let send = |name: &str, phone: &str| {
            save_profile(State(state.clone()), axum::Form(ProfileForm { ticket: ticket.clone(), name: name.into(), phone: phone.into(), company: " Analytical  Engines ".into() }))
        };
        let page = |response: axum::response::Response| async move { String::from_utf8(axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };

        // A mistake brings the form back with what was typed, and the app
        // has heard nothing yet.
        let again = page(send("Ada Lovelace", "not a number").await).await;
        assert!(again.contains("look right") && again.contains("value=\"Ada Lovelace\"") && !again.contains("localhost:4242"));
        let nameless = page(send("   ", "").await).await;
        assert!(nameless.contains("Please add your name."));
        let saved: (String,) = sqlx::query_as("SELECT name FROM users WHERE id = ?").bind(&user_id).fetch_one(&pool).await.unwrap();
        assert_eq!(saved.0, "");

        // Right this time: saved, and the browser goes on to the app.
        let done = page(send(" Ada  Lovelace ", "+44 20 7946 0958").await).await;
        assert!(done.contains("url=http://localhost:4242/?token=the-token&amp;user_id="));
        let saved: (String, String, String) = sqlx::query_as("SELECT name, phone, company FROM users WHERE id = ?").bind(&user_id).fetch_one(&pool).await.unwrap();
        assert_eq!(saved, ("Ada Lovelace".to_string(), "+44 20 7946 0958".to_string(), "Analytical Engines".to_string()));

        // The ticket is spent: sending the form again reaches nobody.
        let late = page(send("Someone Else", "").await).await;
        assert!(late.contains("ran out"));
        let saved: (String,) = sqlx::query_as("SELECT name FROM users WHERE id = ?").bind(&user_id).fetch_one(&pool).await.unwrap();
        assert_eq!(saved.0, "Ada Lovelace");
    }

    #[tokio::test]
    async fn a_new_account_signing_in_for_a_download_ends_signed_in_with_it_starting() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let state = crate::test_state(pool.clone());
        let user_id = find_or_create_user(&state, "ada@example.com").await.unwrap();
        let ticket = state
            .exchange
            .hold_for_profile(PendingProfile {
                user_id: user_id.clone(),
                token: "the-token".into(),
                destination: Destination::Site { platform: "mac" },
                email: "ada@example.com".into(),
                name: String::new(),
                created_at: Instant::now(),
            })
            .await;
        let response = save_profile(State(state.clone()), axum::Form(ProfileForm { ticket, name: "Ada Lovelace".into(), phone: String::new(), company: String::new() })).await;
        // This browser is now signed in to the website as her, and nothing
        // of the app's own sign-in went to the browser.
        let cookie = response.headers().get(axum::http::header::SET_COOKIE).unwrap().to_str().unwrap().to_string();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax") && !cookie.contains("the-token"));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::COOKIE, cookie.split(';').next().unwrap().parse().unwrap());
        assert_eq!(crate::site::site_user(&headers, &state.jwt_secret), Some(user_id));
        // And the page takes her to the download she asked for.
        let page = String::from_utf8(axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert!(page.contains("url=/download?get=mac") && page.contains("your download") && !page.contains("localhost"));
    }

    #[test]
    fn parses_known_providers_only() {
        assert_eq!(Provider::parse("github"), Some(Provider::Github));
        assert_eq!(Provider::parse("google"), Some(Provider::Google));
        assert_eq!(Provider::parse("facebook"), None);
    }

    #[tokio::test]
    async fn state_round_trips_and_is_single_use() {
        let oauth = OAuthState::new();
        let app = Destination::App { port: 51234, public_key: Some("pub-key".to_string()) };
        let token = oauth.issue(Provider::Github, app.clone()).await;

        assert_eq!(
            oauth.consume(&token, Provider::Google).await,
            None,
            "wrong provider must not match"
        );

        let consumed = oauth.consume(&token, Provider::Github).await;
        assert_eq!(consumed, Some(app));
        assert_eq!(
            oauth.consume(&token, Provider::Github).await,
            None,
            "a state token must be single-use"
        );
    }

    #[tokio::test]
    async fn exchange_code_round_trips_and_is_single_use() {
        let exchange = ExchangeState::new();
        let code = exchange
            .issue("user-1".to_string(), "jwt-xyz".to_string())
            .await;

        let consumed = exchange.consume(&code).await;
        assert_eq!(consumed, Some(("user-1".to_string(), "jwt-xyz".to_string())));
        assert_eq!(
            exchange.consume(&code).await,
            None,
            "an exchange code must be single-use"
        );
    }

    #[test]
    fn encrypted_exchange_code_decrypts_to_the_original() {
        // The actual end-to-end shape of the fix: a client-generated
        // keypair, a code encrypted server-side with the public half,
        // decrypted client-side with the private half — matching exactly
        // what `callback` does server-side and what the IDE's
        // `authenticate_with_browser` does on receiving it.
        let (public, private) = rpc::auth::keypair().unwrap();
        let public_string = String::try_from(public).unwrap();

        let public = PublicKey::try_from(public_string).unwrap();
        let code = random_token();
        let encrypted = public.encrypt_string(&code, EncryptionFormat::V1).unwrap();
        assert_ne!(encrypted, code);

        let decrypted = private.decrypt_string(&encrypted).unwrap();
        assert_eq!(decrypted, code);
    }
}
