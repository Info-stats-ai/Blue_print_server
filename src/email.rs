//! Session invite emails, via Resend's HTTP API.
//!
//! Dormant until configured, same pattern as `oauth.rs`'s provider
//! handlers and `agent.rs`'s missing-API-key path: `send_invite` checks
//! `RESEND_API_KEY`/`INVITE_FROM_EMAIL` first and returns a clear error
//! instead of silently no-op'ing or building a malformed request. A
//! deployment that hasn't set these up yet just can't serve this one
//! endpoint; everything else (including sharing a session id by hand,
//! which this is a convenience wrapper around, not a replacement for)
//! keeps working regardless.
//!
//! The email carries the session's short link (a web page that opens the
//! app on the session) and its six-character code, to type under Join in
//! the app: nothing long to copy.

use anyhow::Context as _;
use serde_json::json;

/// What an invite says: who invited, to what, the short link and the code.
fn invite_text(inviter_email: &str, session_name: &str, join_code: &str, site: &str) -> String {
    format!(
        "{inviter_email} invited you to work on \u{201c}{session_name}\u{201d} in I.\n\n\
         Open this link on a computer that has I installed:\n\n\
         {}/j/{join_code}\n\n\
         Or open I, choose Join, and type this code:\n\n\
         {join_code}\n",
        site.trim_end_matches('/')
    )
}

/// Sends `invitee_email` an invite to join `session_name`, from
/// `inviter_email`, with the session's short `join_code`, via Resend
/// (<https://resend.com/docs/api-reference/emails/send-email>). Returns an
/// error (never a malformed/half-sent request) if `RESEND_API_KEY` or
/// `INVITE_FROM_EMAIL` aren't set.
pub async fn send_invite(
    client: &reqwest::Client,
    invitee_email: &str,
    inviter_email: &str,
    session_name: &str,
    join_code: &str,
) -> anyhow::Result<()> {
    let api_key = std::env::var("RESEND_API_KEY").context("RESEND_API_KEY is not set")?;
    let from = std::env::var("INVITE_FROM_EMAIL").context("INVITE_FROM_EMAIL is not set")?;
    let site = std::env::var("PUBLIC_BASE_URL").unwrap_or_else(|_| "https://i-ide.dev".to_string());

    let subject = format!("{inviter_email} invited you to \u{201c}{session_name}\u{201d} on I");
    let text = invite_text(inviter_email, session_name, join_code, &site);

    let response = client
        .post("https://api.resend.com/emails")
        .bearer_auth(api_key)
        .json(&json!({
            "from": from,
            "to": [invitee_email],
            "subject": subject,
            "text": text,
        }))
        .send()
        .await
        .context("failed to reach the email provider")?;

    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("email provider rejected the invite: {body}");
    }
    Ok(())
}

/// Tells the site's owner that `signup` joined the waitlist (`total` people
/// so far). Sent to `WAITLIST_NOTIFY_EMAIL`; skipped quietly when that isn't
/// set, and an error when it is but sending isn't set up.
pub async fn notify_waitlist_signup(client: &reqwest::Client, signup: &str, total: i64) -> anyhow::Result<()> {
    let Some(to) = std::env::var("WAITLIST_NOTIFY_EMAIL").ok().filter(|to| !to.trim().is_empty()) else {
        return Ok(());
    };
    let api_key = std::env::var("RESEND_API_KEY").context("RESEND_API_KEY is not set")?;
    let from = std::env::var("INVITE_FROM_EMAIL").context("INVITE_FROM_EMAIL is not set")?;
    let response = client
        .post("https://api.resend.com/emails")
        .bearer_auth(api_key)
        .json(&json!({
            "from": from,
            "to": [to.trim()],
            "reply_to": signup,
            "subject": format!("New waitlist signup: {signup}"),
            "text": format!("{signup} joined the I waitlist.\n\nThat's {total} {} so far. Reply to this email to write to them.\n", if total == 1 { "person" } else { "people" }),
        }))
        .send()
        .await
        .context("failed to reach the email provider")?;
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("email provider rejected the waitlist notice: {body}");
    }
    Ok(())
}

/// Writes to the site's owner (the address in `WAITLIST_NOTIFY_EMAIL`):
/// skipped quietly when that isn't set, an error when it is but sending
/// isn't set up.
pub async fn notify_owner(client: &reqwest::Client, subject: &str, text: &str) -> anyhow::Result<()> {
    let Some(to) = std::env::var("WAITLIST_NOTIFY_EMAIL").ok().filter(|to| !to.trim().is_empty()) else {
        return Ok(());
    };
    let api_key = std::env::var("RESEND_API_KEY").context("RESEND_API_KEY is not set")?;
    let from = std::env::var("INVITE_FROM_EMAIL").context("INVITE_FROM_EMAIL is not set")?;
    let response = client
        .post("https://api.resend.com/emails")
        .bearer_auth(api_key)
        .json(&json!({ "from": from, "to": [to.trim()], "subject": subject, "text": text }))
        .send()
        .await
        .context("failed to reach the email provider")?;
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("email provider rejected the note to the owner: {body}");
    }
    Ok(())
}

/// Welcomes `signup` to the waitlist. Sent once per address (the signup
/// handler only calls it for a new one), from `INVITE_FROM_EMAIL`.
pub async fn send_waitlist_welcome(client: &reqwest::Client, signup: &str) -> anyhow::Result<()> {
    let api_key = std::env::var("RESEND_API_KEY").context("RESEND_API_KEY is not set")?;
    let from = std::env::var("INVITE_FROM_EMAIL").context("INVITE_FROM_EMAIL is not set")?;
    let site = std::env::var("PUBLIC_BASE_URL").unwrap_or_else(|_| "https://i-ide.dev".to_string());
    let mut message = json!({
        "from": from,
        "to": [signup],
        "subject": "You're on the I waitlist",
        "text": format!(
            "Thanks for joining the waitlist for I, the code editor where your whole team and every AI work in sync.\n\n\
             We'll email you as soon as your spot opens up. Until then, you can read how it works at {site}/docs.\n\n\
             If you didn't sign up, you can ignore this email; you won't hear from us again.\n"
        ),
    });
    if let Some(reply_to) = std::env::var("WAITLIST_NOTIFY_EMAIL").ok().filter(|to| !to.trim().is_empty()) {
        message["reply_to"] = json!(reply_to.trim());
    }
    let response = client
        .post("https://api.resend.com/emails")
        .bearer_auth(api_key)
        .json(&message)
        .send()
        .await
        .context("failed to reach the email provider")?;
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("email provider rejected the welcome email: {body}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invite_carries_the_short_link_and_code_and_nothing_long() {
        let text = invite_text("ana@example.test", "Shop Front", "K7QF3M", "https://i-ide.dev/");
        assert!(text.contains("https://i-ide.dev/j/K7QF3M\n"));
        assert!(text.contains("type this code:\n\nK7QF3M\n"));
        assert!(text.contains("ana@example.test invited you to work on \u{201c}Shop Front\u{201d}"));
        assert!(!text.contains("i-ide://") && text.lines().all(|line| line.len() < 90), "{text}");
    }
}
