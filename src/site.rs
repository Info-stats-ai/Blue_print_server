//! The public website: home, download, docs and the sign-in page the IDE opens.
//!
//! Pages are compiled in, so a deploy can't lose them. Home, download and docs
//! are reached through `preview::fallback`, so they never shadow a path of an
//! app someone is sharing. The sign-in page lives under `/auth`, which is
//! already this server's own.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Utc;
use serde::Deserialize;

use crate::AppState;
use crate::errors::AppError;
use crate::models::OkResponse;

const CSS: &str = include_str!("../site/style.css");
const NAV: &str = include_str!("../site/nav.html");
const SIM: &str = include_str!("../site/claim-sim.js");
const HOME: &str = include_str!("../site/index.html");
const DOWNLOAD: &str = include_str!("../site/download.html");
const NUMBERS: &str = include_str!("../site/numbers.html");
const FEEDBACK: &str = include_str!("../site/feedback.html");
const JOIN: &str = include_str!("../site/join.html");
/// The one-line installs: fetched by `curl … | sh` and `irm … | iex`.
const INSTALL_SH: &str = include_str!("../site/install.sh");
const INSTALL_PS1: &str = include_str!("../site/install.ps1");
const DOCS: &str = include_str!("../site/docs.html");
const SIGNIN: &str = include_str!("../site/signin.html");
const PROFILE: &str = include_str!("../site/profile.html");
const SIGNED_IN: &str = include_str!("../site/signed-in.html");
const PHONE: &str = include_str!("../site/phone.html");

const DOC_PAGES: &[(&str, &str)] = &[
    ("why-i", include_str!("../site/docs/why-i.html")),
    ("getting-started", include_str!("../site/docs/getting-started.html")),
    ("installation", include_str!("../site/docs/installation.html")),
    ("interface", include_str!("../site/docs/interface.html")),
    ("solo", include_str!("../site/docs/solo.html")),
    ("ai-setup", include_str!("../site/docs/ai-setup.html")),
    ("agent-panel", include_str!("../site/docs/agent-panel.html")),
    ("editing", include_str!("../site/docs/editing.html")),
    ("navigation", include_str!("../site/docs/navigation.html")),
    ("terminal-tasks", include_str!("../site/docs/terminal-tasks.html")),
    ("git", include_str!("../site/docs/git.html")),
    ("extensions", include_str!("../site/docs/extensions.html")),
    ("settings", include_str!("../site/docs/settings.html")),
    ("i-mode", include_str!("../site/docs/i-mode.html")),
    ("tutorial", include_str!("../site/docs/tutorial.html")),
    ("sessions", include_str!("../site/docs/sessions.html")),
    ("invites", include_str!("../site/docs/invites.html")),
    ("chat", include_str!("../site/docs/chat.html")),
    ("your-ai", include_str!("../site/docs/your-ai.html")),
    ("live-editing", include_str!("../site/docs/live-editing.html")),
    ("tasks", include_str!("../site/docs/tasks.html")),
    ("team-tab", include_str!("../site/docs/team-tab.html")),
    ("agent-runs", include_str!("../site/docs/agent-runs.html")),
    ("claims", include_str!("../site/docs/claims.html")),
    ("reference-doc", include_str!("../site/docs/reference-doc.html")),
    ("triage", include_str!("../site/docs/triage.html")),
    ("sign-in", include_str!("../site/docs/sign-in.html")),
    ("settings-reference", include_str!("../site/docs/settings-reference.html")),
    ("controls", include_str!("../site/docs/controls.html")),
    ("limits", include_str!("../site/docs/limits.html")),
    ("security", include_str!("../site/docs/security.html")),
    ("troubleshooting", include_str!("../site/docs/troubleshooting.html")),
    ("faq", include_str!("../site/docs/faq.html")),
];

/// The app icon, also the browser-tab icon.
const LOGO: &[u8] = include_bytes!("../site/logo.png");
/// What a link to the site shows in a post or a chat: the headline, large.
const SHARE: &[u8] = include_bytes!("../site/share.png");

const DOC_OVERVIEW: &str = include_str!("../site/docs/overview.html");

const DOC_IMAGES: &[(&str, &[u8])] = &[
    ("window.jpg", include_bytes!("../site/docs-img/window.jpg")),
    ("home.jpg", include_bytes!("../site/docs-img/home.jpg")),
    ("people-menu.jpg", include_bytes!("../site/docs-img/people-menu.jpg")),
    ("join-request.jpg", include_bytes!("../site/docs-img/join-request.jpg")),
    ("team-chat.jpg", include_bytes!("../site/docs-img/team-chat.jpg")),
    ("team-activity.jpg", include_bytes!("../site/docs-img/team-activity.jpg")),
    ("plan-mode.jpg", include_bytes!("../site/docs-img/plan-mode.jpg")),
    ("signed-out.jpg", include_bytes!("../site/docs-img/signed-out.jpg")),
];

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; \
    style-src 'unsafe-inline' https://fonts.googleapis.com; font-src https://fonts.gstatic.com; \
    script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; \
    base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// What Google Search Console was given for i-ide.dev (added 2026-12-11
/// under the owner's account). It is public by nature: every visitor's
/// browser receives it.
const GOOGLE_SITE_PROOF: &str = "jnNmy0U6YgYTT9eGqshrYXLgLOWH_VFRySR8BEH2Um8";

/// Where search engines should send people, whichever address a page was
/// reached on.
const PUBLIC_SITE: &str = "https://i-ide.dev";

fn indexable(template: &str, path: &str) -> Response {
    let mut head = format!("<link rel=\"canonical\" href=\"{PUBLIC_SITE}{path}\">\n");
    // Google Search Console asks for this on the front page, to show the
    // site is the owner's.
    if path == "/" {
        let proof = std::env::var("GOOGLE_SITE_VERIFICATION")
            .ok()
            .filter(|proof| !proof.is_empty() && proof.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
            .unwrap_or_else(|| GOOGLE_SITE_PROOF.to_string());
        head.push_str(&format!("<meta name=\"google-site-verification\" content=\"{proof}\">\n"));
    }
    // What a link to the page shows when it is shared in a chat or a post.
    let between = |open: &str, close: &str| {
        let start = template.find(open)? + open.len();
        Some(&template[start..start + template[start..].find(close)?])
    };
    if let Some(title) = between("<title>", "</title>") {
        head.push_str(&format!("<meta property=\"og:title\" content=\"{title}\">\n"));
    }
    if let Some(description) = between("<meta name=\"description\" content=\"", "\"") {
        head.push_str(&format!("<meta property=\"og:description\" content=\"{description}\">\n"));
    }
    head.push_str(&format!(
        "<meta property=\"og:type\" content=\"website\">\n<meta property=\"og:url\" content=\"{PUBLIC_SITE}{path}\">\n\
         <meta property=\"og:image\" content=\"{PUBLIC_SITE}/share.png\">\n<meta property=\"og:image:width\" content=\"1200\">\n\
         <meta property=\"og:image:height\" content=\"630\">\n<meta property=\"og:site_name\" content=\"I\">\n\
         <meta name=\"twitter:card\" content=\"summary_large_image\">\n<meta name=\"twitter:image\" content=\"{PUBLIC_SITE}/share.png\">\n"
    ));
    head.push_str("</head>");
    html(&template.replacen("</head>", &head, 1))
}

/// The download page. A platform whose installer is on offer gets a button;
/// with none on offer yet, the page is the waitlist it was before.
fn download_page(installer: impl Fn(&str) -> Option<String>) -> String {
    let platforms = [("mac", "macOS", "Apple silicon"), ("windows", "Windows", "64-bit"), ("linux", "Linux", "x86_64")];
    let offered: Vec<bool> = platforms.iter().map(|(key, ..)| installer(key).is_some()).collect();
    let any = offered.iter().any(|offered| *offered);
    let rows: String = platforms
        .iter()
        .zip(&offered)
        .map(|((key, name, kind), offered)| {
            let action = match (*offered, any) {
                (true, _) => format!("<a class=\"button\" href=\"/download/{key}\" data-platform=\"{key}\">Download</a>"),
                (false, true) => "<span class=\"muted\">Coming soon</span>".to_string(),
                (false, false) => "<span class=\"muted\">Tester builds</span>".to_string(),
            };
            format!("      <div class=\"platform\"><span><b>{name}</b> <span class=\"muted\">{kind}</span></span>{action}</div>\n")
        })
        .collect();
    let command = command_box;
    let unix = "curl -fsSL https://i-ide.dev/install.sh | sh";
    let windows = "irm https://i-ide.dev/install.ps1 | iex";
    let mut first_open = String::new();
    if any {
        // The quickest way in, and on a Mac the one that opens without
        // macOS stopping it: I isn't registered with Apple or Microsoft yet.
        first_open.push_str("    <h2>Or install with one command</h2>\n");
        if offered[0] || offered[2] {
            let who = match (offered[0], offered[2]) {
                (true, true) => "Mac or Linux",
                (true, false) => "Mac",
                _ => "Linux",
            };
            first_open.push_str(&format!(
                "    <p><b>{who}</b>: open <b>Terminal</b>, paste this and press Return. It downloads I, installs it and opens it{}.</p>\n    {}\n",
                if offered[0] { ", with no warning from macOS" } else { "" },
                command(unix)
            ));
        }
        if offered[1] {
            first_open.push_str(&format!(
                "    <p><b>Windows</b>: open <b>PowerShell</b>, paste this and press Enter. It downloads I's setup and runs it.</p>\n    {}\n",
                command(windows)
            ));
        }
        // Shown when Download is pressed: what to do with the file.
        if offered[0] {
            first_open.push_str(&format!(
                "    <div class=\"after\" id=\"after-mac\" hidden>\n\
                 \x20     <h2>Your download has started. To open it on a Mac</h2>\n\
                 \x20     <ol>\n\
                 \x20       <li>Open the file and drag <b>I</b> into <b>Applications</b>.</li>\n\
                 \x20       <li>macOS won't open it by itself yet, because I isn't registered with Apple. Open <b>Terminal</b>, paste this and press Return:</li>\n\
                 \x20     </ol>\n\
                 \x20     {}\n\
                 \x20     <p class=\"muted\">Without Terminal: open I, choose <b>Done</b> on the warning, then go to <b>System Settings &gt; Privacy &amp; Security</b> and choose <b>Open Anyway</b> next to I. Either way, you do it once.</p>\n\
                 \x20   </div>\n",
                command("xattr -dr com.apple.quarantine /Applications/I.app &amp;&amp; open /Applications/I.app")
            ));
        }
        if offered[1] {
            first_open.push_str(
                "    <div class=\"after\" id=\"after-windows\" hidden>\n\
                 \x20     <h2>Your download has started. To install it on Windows</h2>\n\
                 \x20     <ol>\n\
                 \x20       <li>Open the setup file.</li>\n\
                 \x20       <li>If Windows says it protected your PC, choose <b>More info</b>, then <b>Run anyway</b>. I isn't registered with Microsoft yet.</li>\n\
                 \x20       <li>Open <b>I</b> from the Start menu.</li>\n\
                 \x20     </ol>\n\
                 \x20   </div>\n",
            );
        }
        if offered[2] {
            first_open.push_str(&format!(
                "    <div class=\"after\" id=\"after-linux\" hidden>\n\
                 \x20     <h2>Your download has started. To install it on Linux</h2>\n\
                 \x20     <p>In the folder with the file, run:</p>\n\
                 \x20     {}\n\
                 \x20   </div>\n",
                command("tar -xzf I-linux-x86_64.tar.gz &amp;&amp; cd I-*-linux-x86_64 &amp;&amp; ./install.sh")
            ));
        }
        first_open.push_str(
            "    <h2>Then</h2>\n\
             \x20   <p>Sign in once with GitHub or Google. After that you can work alone, or start a session and invite your team.</p>\n\
             \x20   <p class=\"muted\">I counts that the app was opened, for how long, and whether you were in a session. It never sends us your code, your files' names or what you and your AI say. <a href=\"/docs/faq#what-we-count\">What we count</a></p>",
        );
    }
    let first_open = first_open.as_str();
    let (lede, label, footer) = if any {
        (
            "Free to download. Sign in once when it opens, then work alone or with your team and everyone's AI in one live session.",
            "Not your platform yet, or want news? Leave your email",
            "I is new. <a href=\"/feedback\">Tell us what breaks</a>.",
        )
    } else {
        (
            "I-IDE isn't publicly available yet. Join the waitlist and we'll email you when a build is ready for your team.",
            "Work email",
            "I-IDE is in private development.",
        )
    };
    DOWNLOAD
        .replace("{{LEDE}}", lede)
        .replace("{{PLATFORMS}}", rows.trim_end())
        .replace("{{FIRST_OPEN}}", first_open)
        .replace("{{WAITLIST_LABEL}}", label)
        .replace("{{FOOTER}}", footer)
}

/// A command in a box, with a button that copies it. `text` is HTML-escaped
/// by the caller where it needs to be.
fn command_box(text: &str) -> String {
    format!("<div class=\"command\"><code>{text}</code><button type=\"button\" class=\"copy\" data-copy=\"{text}\">Copy</button></div>")
}

/// The page behind a session's short link. With I installed it opens the
/// session. Without it, one pasted line installs I and goes into the
/// session, so an invite is never a dead end for someone new.
pub fn join_page(code: &str, installer: impl Fn(&str) -> Option<String>) -> Response {
    let offered = ["mac", "windows", "linux"].map(|platform| installer(platform).is_some());
    let mut new = String::new();
    if offered.iter().any(|offered| *offered) {
        new.push_str("    <h2>New to I? One line gets you in</h2>\n");
        if offered[0] || offered[2] {
            let who = match (offered[0], offered[2]) {
                (true, true) => "Mac or Linux",
                (true, false) => "Mac",
                _ => "Linux",
            };
            new.push_str(&format!(
                "    <div id=\"line-unix\"><p><b>{who}</b>: open <b>Terminal</b>, paste this and press Return. It installs I, opens it, and takes you into the session once you sign in.</p>\n    {}</div>\n",
                command_box(&format!("curl -fsSL https://i-ide.dev/install.sh | sh -s -- {code}"))
            ));
        }
        if offered[1] {
            new.push_str(&format!(
                "    <div id=\"line-windows\"><p><b>Windows</b>: open <b>PowerShell</b>, paste this and press Enter. It installs I, opens it, and takes you into the session once you sign in.</p>\n    {}</div>\n",
                command_box(&format!("$env:I_JOIN='{code}'; irm https://i-ide.dev/install.ps1 | iex"))
            ));
        }
        new.push_str("    <p class=\"muted\">It's free. Or <a href=\"/download\">download I</a> yourself, then open this page again.</p>\n");
    } else {
        new.push_str("    <p class=\"muted\">New to I? <a href=\"/download\">Get it here</a>, then open this page again.</p>\n");
    }
    html(&JOIN.replace("{{LINK}}", &format!("i-ide://i-mode/join/{code}")).replace("{{CODE}}", code).replace("{{NEW}}", new.trim_end()))
}

/// What the button at the top right says once an installer is on offer:
/// the system by name while there is only one, so nobody on another system
/// is promised something that isn't there.
fn download_label(installer: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let offered: Vec<&str> = ["mac", "windows", "linux"].into_iter().filter(|platform| installer(platform).is_some()).collect();
    match offered.as_slice() {
        [] => None,
        ["mac"] => Some("Download for macOS"),
        ["windows"] => Some("Download for Windows"),
        ["linux"] => Some("Download for Linux"),
        _ => Some("Download"),
    }
}

/// The mark alone, as the menu draws it.
fn logo() -> &'static str {
    let start = NAV.find("<svg").unwrap_or(0);
    let end = NAV.find("</svg>").map_or(start, |end| end + "</svg>".len());
    &NAV[start..end]
}

/// Text made safe to sit inside a page or one of its attributes.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn html(template: &str) -> Response {
    // Once an installer is on offer, every "Join the waitlist" button is a
    // way to it.
    let template = match download_label(crate::usage::installer) {
        Some(label) => std::borrow::Cow::Owned(template.replace("{{NAV}}", NAV).replace("Join the waitlist <span", &format!("{label} <span"))),
        None => std::borrow::Cow::Borrowed(template),
    };
    let body = template
        .replace("{{CSS}}", CSS)
        .replace("{{NAV}}", NAV)
        .replace("{{LOGO}}", logo())
        .replace("{{SIM}}", SIM)
        .replacen("</head>", "<link rel=\"icon\" type=\"image/png\" href=\"/logo.png\">\n</head>", 1);
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response()
}

/// The website's page at `path`, for requests no route or shared app claimed.
pub fn page(path: &str) -> Response {
    match path.trim_end_matches('/') {
        "" => indexable(HOME, "/"),
        "/download" => indexable(&download_page(crate::usage::installer), "/download"),
        // The owner's numbers: the page is plain, the numbers need the key.
        "/numbers" => html(NUMBERS),
        // Where the app's Help menu sends someone with a problem or an idea.
        "/feedback" => indexable(FEEDBACK, "/feedback"),
        // A session on a phone: reached by a link from the app.
        "/phone" => html(PHONE),
        "/logo.png" | "/favicon.ico" => (
            [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "public, max-age=86400")],
            LOGO,
        )
            .into_response(),
        "/share.png" => (
            [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "public, max-age=86400")],
            SHARE,
        )
            .into_response(),
        "/robots.txt" => plain(format!("User-agent: *\nAllow: /\nSitemap: {PUBLIC_SITE}/sitemap.xml\n"), "text/plain"),
        "/sitemap.xml" => plain(sitemap(), "application/xml"),
        "/install.sh" => plain(INSTALL_SH.to_string(), "text/plain; charset=utf-8"),
        "/install.ps1" => plain(INSTALL_PS1.to_string(), "text/plain; charset=utf-8"),
        // Google Search Console's other way of checking the site is the
        // owner's: a file it names, holding its own name.
        "/google8037f3b020bed852.html" => plain("google-site-verification: google8037f3b020bed852.html".to_string(), "text/html"),
        "/docs" => doc_page(DOC_OVERVIEW),
        "/docs/search.json" => doc_search_index(),
        path if path.strip_prefix("/docs/").is_some_and(|slug| doc_article(slug).is_some()) => {
            doc_page(doc_article(&path["/docs/".len()..]).unwrap_or(DOC_OVERVIEW))
        }
        path if path.starts_with("/docs/img/") => doc_image(&path["/docs/img/".len()..]),
        path if path.starts_with("/docs/") || path.starts_with("/releases") || path.starts_with("/channel") => {
            Redirect::permanent(legacy_doc_target(path)).into_response()
        }
        _ => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

/// The app inherited links to Zed's docs layout, such as `/docs/linux`.
/// Each goes to the closest page here instead of a dead end.
fn legacy_doc_target(path: &str) -> &'static str {
    const TARGETS: &[(&str, &str)] = &[
        ("/docs/linux", "/docs/installation"),
        ("/docs/windows", "/docs/installation"),
        ("/docs/macos", "/docs/installation"),
        ("/docs/getting-started", "/docs/getting-started"),
        ("/docs/configuring-languages", "/docs/editing"),
        ("/docs/languages", "/docs/editing"),
        ("/docs/completions", "/docs/editing"),
        ("/docs/editor", "/docs/editing"),
        ("/docs/multibuffers", "/docs/editing"),
        ("/docs/markdown", "/docs/editing"),
        ("/docs/key-bindings", "/docs/settings"),
        ("/docs/settings", "/docs/settings"),
        ("/docs/themes", "/docs/settings"),
        ("/docs/icon-themes", "/docs/settings"),
        ("/docs/vim", "/docs/settings"),
        ("/docs/telemetry", "/docs/settings-reference"),
        ("/docs/tasks", "/docs/terminal-tasks"),
        ("/docs/debugger", "/docs/terminal-tasks"),
        ("/docs/repl", "/docs/terminal-tasks"),
        ("/docs/git", "/docs/git"),
        ("/docs/ai", "/docs/ai-setup"),
        ("/docs/remote-development", "/docs/faq"),
        ("/releases", "/download"),
        ("/channel", "/"),
    ];
    TARGETS
        .iter()
        .find(|(prefix, _)| path == *prefix || path.starts_with(&format!("{prefix}/")) || path.starts_with(&format!("{prefix}.")))
        .map_or("/docs", |(_, target)| target)
}

fn doc_article(slug: &str) -> Option<&'static str> {
    DOC_PAGES.iter().find(|(page, _)| *page == slug).map(|(_, article)| *article)
}

/// A value from an article's opening tag, such as `data-title`.
fn article_attribute<'a>(article: &'a str, name: &str) -> &'a str {
    article
        .split_once(&format!("{name}=\""))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map_or("", |(value, _)| value)
}

/// Every page in reading order: the overview, then the index's order.
fn doc_articles() -> impl Iterator<Item = &'static str> {
    std::iter::once(DOC_OVERVIEW).chain(DOC_PAGES.iter().map(|(_, article)| *article))
}

fn pager_link(article: Option<&str>, label: &str) -> String {
    article.map_or_else(
        || "<span></span>".to_string(),
        |article| {
            format!(
                "<a href=\"{}\"><small>{label}</small>{}</a>",
                article_attribute(article, "data-page"),
                article_attribute(article, "data-title"),
            )
        },
    )
}

/// One docs page: the shared index, with this page marked and its group open.
fn doc_page(article: &str) -> Response {
    let path = article_attribute(article, "data-page");
    let articles: Vec<&str> = doc_articles().collect();
    let position = articles.iter().position(|other| *other == article).unwrap_or(0);
    let pager = format!(
        "<nav class=\"pager\" aria-label=\"Previous and next pages\">{}{}</nav>",
        pager_link(position.checked_sub(1).map(|previous| articles[previous]), "Previous"),
        pager_link(articles.get(position + 1).copied(), "Next"),
    );
    let mut page = DOCS
        .replace("{{TITLE}}", article_attribute(article, "data-title"))
        .replace("{{ARTICLE}}", article)
        .replace("{{PAGER}}", &pager);
    let link = format!("<a href=\"{path}\"");
    if let Some(at) = page.find(&link) {
        page.insert_str(at + "<a ".len(), "aria-current=\"page\" ");
        if let Some(group) = page[..at].rfind("<details>") {
            page.insert_str(group + "<details".len(), " open");
        }
    }
    indexable(&page, path)
}

fn plain(body: String, content_type: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

fn sitemap() -> String {
    let urls: String = ["/", "/download"]
        .into_iter()
        .chain(doc_articles().map(|article| article_attribute(article, "data-page")))
        .map(|path| format!("<url><loc>{PUBLIC_SITE}{path}</loc></url>"))
        .collect();
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{urls}</urlset>")
}

fn strip_tags(fragment: &str) -> String {
    let mut text = String::with_capacity(fragment.len());
    let mut in_tag = false;
    for character in fragment.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn doc_search_index() -> Response {
    let pages: Vec<_> = doc_articles()
        .map(|article| {
            serde_json::json!({
                "path": article_attribute(article, "data-page"),
                "title": article_attribute(article, "data-title"),
                "group": article_attribute(article, "data-group"),
                "text": strip_tags(article),
            })
        })
        .collect();
    Json(pages).into_response()
}


fn doc_image(name: &str) -> Response {
    match DOC_IMAGES.iter().find(|(image, _)| *image == name) {
        Some((_, bytes)) => (
            [(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "public, max-age=3600")],
            *bytes,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct SigninQuery {
    pub redirect_port: Option<u16>,
    pub public_key: Option<String>,
}

/// `GET /auth/signin`: the page the IDE opens. The provider buttons carry the
/// IDE's port and key on to `oauth::start`. Opened from the website there's no
/// IDE waiting, so it points to the app instead.
pub async fn signin(Query(query): Query<SigninQuery>) -> Response {
    let (from_ide, from_web) = match query.redirect_port {
        Some(port) => {
            let mut params = format!("redirect_port={port}");
            if let Some(public_key) = &query.public_key {
                params.push_str(&format!("&public_key={}", urlencoding::encode(public_key)));
            }
            (params, "hidden")
        }
        None => (String::new(), ""),
    };
    let ide_hidden = if query.redirect_port.is_some() { "" } else { "hidden" };
    html(
        &SIGNIN
            .replace("{{PARAMS}}", &from_ide)
            .replace("{{IDE_HIDDEN}}", ide_hidden)
            .replace("{{WEB_HIDDEN}}", from_web),
    )
}

/// The form a new account fills in after choosing GitHub or Google.
/// `problem` says what to fix when the form came back.
pub fn profile_page(ticket: &str, email: &str, name: &str, phone: &str, company: &str, problem: &str) -> Response {
    html(
        &PROFILE
            .replace("{{TICKET}}", &escape(ticket))
            .replace("{{EMAIL}}", &escape(email))
            .replace("{{NAME_FOCUS}}", if name.is_empty() { " autofocus" } else { "" })
            .replace("{{NAME}}", &escape(name))
            .replace("{{PHONE}}", &escape(phone))
            .replace("{{COMPANY}}", &escape(company))
            .replace("{{PROBLEM_HIDDEN}}", if problem.is_empty() { " hidden" } else { "" })
            .replace("{{PROBLEM}}", &escape(problem)),
    )
}

/// The last page of a sign-in. With `onward` it sends the browser to the
/// app on the person's own computer; without, it only says they're done.
pub fn signed_in_page(onward: Option<&str>) -> Response {
    let (refresh, text, action) = match onward {
        Some(address) => {
            let address = escape(address);
            (
                format!("<meta http-equiv=\"refresh\" content=\"0; url={address}\">\n"),
                "Taking you back to I\u{2026}",
                format!("<p class=\"sub small\">Nothing happening? <a href=\"{address}\">Continue</a></p>"),
            )
        }
        None => (String::new(), "You can close this tab and go back to I.", String::new()),
    };
    html(
        &SIGNED_IN
            .replace("{{REFRESH}}", &refresh)
            .replace("{{ICON_HIDDEN}}", "")
            .replace("{{TITLE}}", "You're signed in")
            .replace("{{TEXT}}", text)
            .replace("{{ACTION}}", &action),
    )
}

/// `GET /auth/done`: where the app can send the browser once it has the
/// sign-in.
pub async fn signed_in() -> Response {
    signed_in_page(None)
}

/// A profile form that was left too long, or opened twice.
pub fn signin_expired_page() -> Response {
    html(
        &SIGNED_IN
            .replace("{{REFRESH}}", "")
            .replace("{{ICON_HIDDEN}}", " hidden")
            .replace("{{TITLE}}", "That sign-in ran out")
            .replace("{{TEXT}}", "A sign-in waits ten minutes, to keep your account safe. Go back to I and click Sign in again.")
            .replace("{{ACTION}}", ""),
    )
}

#[derive(Debug, Deserialize)]
pub struct WaitlistRequest {
    pub email: String,
}

fn looks_like_email(email: &str) -> bool {
    email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(name, domain)| !name.is_empty() && domain.contains('.') && !domain.contains('@'))
}

/// `POST /waitlist`. Joining twice looks the same as joining once, so this
/// can't be used to find out who has signed up.
pub async fn join_waitlist(
    State(state): State<AppState>,
    Json(payload): Json<WaitlistRequest>,
) -> Result<Json<OkResponse>, AppError> {
    let email = payload.email.trim().to_lowercase();
    if !looks_like_email(&email) {
        return Err(AppError::BadRequest("enter a valid email address".into()));
    }
    let joined = sqlx::query("INSERT OR IGNORE INTO waitlist (email, created_at) VALUES (?, ?)")
        .bind(&email)
        .bind(Utc::now())
        .execute(&state.pool)
        .await?
        .rows_affected()
        > 0;
    // A new signup gets a welcome email and the owner a notice; the person
    // signing up never waits on either, and a repeat signup sends nothing.
    if joined {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM waitlist").fetch_one(&state.pool).await.unwrap_or(0);
        let client = state.http_client.clone();
        tokio::spawn(async move {
            if let Err(error) = crate::email::send_waitlist_welcome(&client, &email).await {
                eprintln!("waitlist: couldn't send the welcome email: {error:#}");
            }
            if let Err(error) = crate::email::notify_waitlist_signup(&client, &email, total).await {
                eprintln!("waitlist: couldn't send the signup notice: {error:#}");
            }
        });
    }
    Ok(Json(OkResponse { ok: true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plausible_addresses_join_the_waitlist() {
        assert!(looks_like_email("a@b.co"));
        assert!(!looks_like_email("a@b"));
        assert!(!looks_like_email("@b.co"));
        assert!(!looks_like_email("a b@c.co"));
        assert!(!looks_like_email("a@b@c.co"));
    }

    #[test]
    fn every_docs_page_has_a_route_and_unknown_ones_dont() {
        for (slug, article) in DOC_PAGES {
            assert!(article.contains(&format!("data-page=\"/docs/{slug}\"")), "{slug}");
            assert_eq!(page(&format!("/docs/{slug}")).status(), StatusCode::OK);
        }
        // Unknown docs paths, such as old links from the app, go to the docs home.
        assert_eq!(page("/docs/nope").headers()[header::LOCATION], "/docs");
    }

    async fn body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn docs_links_and_images_all_resolve() {
        for article in doc_articles() {
            for link in article.split("href=\"/docs/").skip(1) {
                let target = link.split(['"', '#']).next().unwrap();
                assert_eq!(page(&format!("/docs/{target}")).status(), StatusCode::OK, "link to {target}");
            }
            for image in article.split("src=\"/docs/img/").skip(1) {
                let name = image.split('"').next().unwrap();
                assert_eq!(doc_image(name).status(), StatusCode::OK, "image {name}");
            }
        }
    }

    #[tokio::test]
    async fn each_docs_page_holds_only_its_own_content() {
        let claims = body(page("/docs/claims")).await;
        assert_eq!(claims.matches("<article").count(), 1);
        assert!(claims.contains("<title>Function claims | I-IDE Docs</title>"));
        assert!(claims.contains("<a aria-current=\"page\" href=\"/docs/claims\""));
        assert!(claims.contains("<details open><summary>I extras"));
        assert_eq!(claims.matches("<details open>").count(), 1);
        assert!(!claims.contains("Tutorial: your first team session</h1>"));
        assert!(claims.contains("<small>Previous</small>"));
        assert!(claims.contains("<small>Next</small>"));

        let overview = body(page("/docs")).await;
        assert_eq!(overview.matches("<article").count(), 1);
        assert!(overview.contains("<link rel=\"canonical\" href=\"https://i-ide.dev/docs\">"));
        assert!(!overview.contains("<small>Previous</small>"));
    }

    #[test]
    fn old_zed_docs_links_land_on_a_real_page() {
        for (old, new) in [
            ("/docs/linux", "/docs/installation"),
            ("/docs/languages/python", "/docs/editing"),
            ("/docs/ai/external-agents", "/docs/ai-setup"),
            ("/docs/getting-started.html", "/docs/getting-started"),
            ("/docs/nightly/settings", "/docs"),
            ("/releases", "/download"),
        ] {
            let response = page(old);
            assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT, "{old}");
            assert_eq!(response.headers()[header::LOCATION], new, "{old}");
        }
        assert_eq!(page("/docs/claims").status(), StatusCode::OK);
        assert_eq!(page("/nope").status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_invite_page_gets_a_newcomer_in() {
        // One line installs I and goes into the session, for the systems on offer.
        let page = body(join_page("K7QF3M", |platform| (platform != "windows").then(|| "https://example.com/i".to_string()))).await;
        assert!(page.contains("href=\"i-ide://i-mode/join/K7QF3M\""));
        assert!(page.contains("curl -fsSL https://i-ide.dev/install.sh | sh -s -- K7QF3M") && !page.contains("install.ps1"));
        assert!(!page.contains("{{CODE}}") && !page.contains("{{NEW}}") && !page.contains("{{LINK}}"));
        let page = body(join_page("K7QF3M", |platform| (platform == "windows").then(|| "https://example.com/i".to_string()))).await;
        assert!(page.contains("$env:I_JOIN='K7QF3M'; irm https://i-ide.dev/install.ps1 | iex") && !page.contains("install.sh"));
        // Nothing on offer yet: the way to the download page.
        let page = body(join_page("K7QF3M", |_| None)).await;
        assert!(page.contains("Get it here") && !page.contains("install.sh"));
        // The install scripts take the code.
        assert!(INSTALL_SH.contains("i-ide://i-mode/join/$code") && INSTALL_PS1.contains("i-ide://i-mode/join/$code"));
    }

    #[test]
    fn the_download_page_offers_what_there_is() {
        // Nothing on offer yet: the waitlist, as before.
        let closed = download_page(|_| None);
        assert!(closed.contains("isn't publicly available yet") && closed.contains("Tester builds"));
        assert!(!closed.contains("/download/mac") && !closed.contains("Open Anyway") && !closed.contains("{{LEDE}}") && !closed.contains("{{PLATFORMS}}") && !closed.contains("{{FIRST_OPEN}}"));
        // The Mac installer alone: its button, how to open it the first
        // time, and the other two said to be coming.
        let mac = download_page(|platform| (platform == "mac").then(|| "https://example.com/I.dmg".to_string()));
        assert!(mac.contains("href=\"/download/mac\"") && mac.contains("Open Anyway") && mac.contains("Sign in once"));
        assert_eq!(mac.matches("Coming soon").count(), 2);
        assert!(!mac.contains("/download/windows") && !mac.contains("isn't publicly available") && !mac.contains("{{WAITLIST_LABEL}}") && !mac.contains("{{FOOTER}}"));
        // Each offered system has its one-line install, and help that
        // shows when Download is pressed.
        assert!(mac.contains("curl -fsSL https://i-ide.dev/install.sh | sh") && mac.contains("id=\"after-mac\"") && !mac.contains("install.ps1"));
        // Windows alone: no Mac steps.
        let windows = download_page(|platform| (platform == "windows").then(|| "https://example.com/I.zip".to_string()));
        assert!(windows.contains("href=\"/download/windows\"") && !windows.contains("Open Anyway"));
        assert!(windows.contains("irm https://i-ide.dev/install.ps1 | iex") && !windows.contains("install.sh"));
        // The scripts themselves are served as plain text.
        assert!(INSTALL_SH.starts_with("#!/bin/sh") && INSTALL_SH.contains("/download/mac") && INSTALL_SH.contains("/download/linux"));
        assert!(INSTALL_PS1.contains("/download/windows"));
    }

    #[tokio::test]
    async fn the_sitemap_lists_every_page() {
        let sitemap = body(page("/sitemap.xml")).await;
        assert!(sitemap.contains("<loc>https://i-ide.dev/docs/tutorial</loc>"));
        assert!(body(page("/robots.txt")).await.contains("Sitemap: https://i-ide.dev/sitemap.xml"));
    }

    #[tokio::test]
    async fn a_shared_link_shows_the_large_picture() {
        let home = body(page("/")).await;
        assert!(home.contains("<meta property=\"og:image\" content=\"https://i-ide.dev/share.png\">"));
        assert!(home.contains("<meta name=\"twitter:card\" content=\"summary_large_image\">"));
        let picture = page("/share.png");
        assert!(picture.status().is_success());
        assert_eq!(picture.headers()[header::CONTENT_TYPE], "image/png");
    }

    #[tokio::test]
    async fn search_covers_every_page() {
        let index: serde_json::Value = serde_json::from_str(&body(page("/docs/search.json")).await).unwrap();
        assert_eq!(index.as_array().unwrap().len(), DOC_PAGES.len() + 1);
        assert!(index.to_string().contains("Collision avoided"));
        assert!(!index.to_string().contains("<strong>"));
    }

    #[test]
    fn the_top_button_names_the_only_system_on_offer() {
        let only = |wanted: &'static [&'static str]| move |platform: &str| wanted.contains(&platform).then(|| "https://example.com/i".to_string());
        assert_eq!(download_label(only(&[])), None);
        assert_eq!(download_label(only(&["mac"])), Some("Download for macOS"));
        assert_eq!(download_label(only(&["mac", "linux"])), Some("Download"));
    }

    #[tokio::test]
    async fn a_profile_form_keeps_what_was_typed_and_nothing_runs() {
        let page = body(profile_page("tick\"et", "a@b.co", "Ada <b>", "+1 555", "R&D", "Please add your name.")).await;
        assert!(page.contains("value=\"tick&quot;et\"") && page.contains("Signed in as a@b.co"));
        assert!(page.contains("value=\"Ada &lt;b&gt;\"") && page.contains("value=\"R&amp;D\"") && page.contains("value=\"+1 555\""));
        assert!(page.contains("Please add your name.") && !page.contains("<b>\"") && !page.contains("{{"));
        // A name the provider gave leaves the cursor alone; an empty one gets it.
        assert!(!page.contains("autofocus"));
        assert!(body(profile_page("t", "a@b.co", "", "", "", "")).await.contains(" autofocus"));
    }

    #[tokio::test]
    async fn the_last_page_sends_the_browser_back_to_the_app() {
        let page = body(signed_in_page(Some("http://localhost:4242/?encrypted_code=a%3D&x=1"))).await;
        assert!(page.contains("<meta http-equiv=\"refresh\" content=\"0; url=http://localhost:4242/?encrypted_code=a%3D&amp;x=1\">"));
        assert!(page.contains("You're signed in") && !page.contains("{{"));
        let done = body(signed_in_page(None)).await;
        assert!(!done.contains("http-equiv") && done.contains("close this tab"));
        let late = body(signin_expired_page()).await;
        assert!(late.contains("ran out") && late.contains("auth-check\" aria-hidden=\"true\" hidden"));
    }

    #[tokio::test]
    async fn the_signin_page_passes_the_ides_key_on_safely() {
        let response = signin(Query(SigninQuery {
            redirect_port: Some(4242),
            public_key: Some("a\"><script>".to_string()),
        }))
        .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("/auth/github?redirect_port=4242&public_key=a%22%3E%3Cscript%3E"));
        assert!(body.contains("/auth/google?redirect_port=4242"));
        assert!(!body.contains("a\"><script>"));
    }
}
