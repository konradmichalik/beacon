use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_store::StoreExt;
use tokio::sync::Mutex;

// ── Config types (mirrors JS store) ─────────────────────────────

// `token` is no longer persisted in `settings.json` (see `keychain.rs`), so
// it must deserialize with a default rather than being required — an empty
// string here means "not yet resolved from the Keychain", filled in by
// `resolve_github`/`resolve_gitlab` before a config reaches `fetch_github`/
// `fetch_gitlab`. `keychain_account` is the lookup pointer written by the
// frontend at connect time (or by the startup migration for a pre-Keychain
// install).
#[derive(Deserialize)]
struct GitHubConfig {
    #[serde(default)]
    token: String,
    username: String,
    #[serde(default, rename = "keychainAccount")]
    keychain_account: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitLabConfig {
    #[serde(default)]
    token: String,
    base_url: String,
    username: String,
    #[serde(default)]
    keychain_account: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    #[serde(default = "default_interval")]
    polling_interval: u64,
    #[serde(default)]
    notify_mode: NotifyMode,
    #[serde(default = "default_summary_min")]
    notify_summary_minutes: u64,
    #[serde(default = "default_badge")]
    badge_mode: String,
    #[serde(default = "default_indicator_mode")]
    indicator_mode: String,
    #[serde(default = "default_indicator_color")]
    indicator_color: String,
    #[serde(default)]
    debug_log: bool,
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
enum NotifyMode {
    #[default]
    Disabled,
    Instant,
    Summary,
}

fn default_interval() -> u64 {
    300
}
fn default_summary_min() -> u64 {
    15
}
fn default_badge() -> String {
    "count".into()
}
fn default_indicator_mode() -> String {
    "none".into()
}
fn default_indicator_color() -> String {
    "blue".into()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            polling_interval: default_interval(),
            notify_mode: NotifyMode::default(),
            notify_summary_minutes: default_summary_min(),
            badge_mode: default_badge(),
            indicator_mode: default_indicator_mode(),
            indicator_color: default_indicator_color(),
            debug_log: false,
        }
    }
}

// ── GitHub API types ────────────────────────────────────────────

#[derive(Deserialize)]
struct GHNotification {
    id: String,
    unread: bool,
    reason: String,
    updated_at: String,
    subject: GHSubject,
    repository: GHRepo,
}

#[derive(Deserialize)]
struct GHSubject {
    title: String,
    url: Option<String>,
    #[serde(rename = "type")]
    subject_type: String,
}

#[derive(Deserialize)]
struct GHRepo {
    full_name: String,
    html_url: String,
}

#[derive(Deserialize, Default)]
struct GHDetail {
    html_url: Option<String>,
    state: Option<String>,
    #[serde(default)]
    merged: bool,
    draft: Option<bool>,
    user: Option<GHUser>,
}

#[derive(Deserialize)]
struct GHUser {
    login: String,
    avatar_url: String,
}

/// Detail-derived fields for one notification, cached across polls keyed by
/// `(notification id, updated_at)`. These come from the per-notification detail
/// request; list-level fields (`unread`, `title`, …) are always taken fresh.
#[derive(Clone)]
struct CachedDetail {
    author: Option<Author>,
    state: Option<String>,
    html_url: Option<String>,
    draft: Option<bool>,
}

// ── GitLab API types ────────────────────────────────────────────

#[derive(Deserialize)]
struct GLTodo {
    id: u64,
    #[serde(default)]
    action_name: String,
    #[serde(default)]
    target_type: String,
    #[serde(default)]
    target_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    project: GLProject,
    #[serde(default)]
    target: GLTarget,
    #[serde(default)]
    author: GLAuthor,
}

#[derive(Deserialize, Default)]
struct GLProject {
    #[serde(default)]
    path_with_namespace: String,
}

#[derive(Deserialize, Default)]
struct GLTarget {
    #[serde(default)]
    title: String,
    state: Option<String>,
    updated_at: Option<String>,
}

#[derive(Deserialize, Default)]
struct GLAuthor {
    #[serde(default)]
    username: String,
    #[serde(default)]
    avatar_url: String,
}

// ── Unified notification (emitted to frontend) ──────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct UnifiedNotification {
    id: String,
    source: String,
    #[serde(rename = "type")]
    kind: String,
    title: String,
    repository: String,
    url: String,
    reason: String,
    unread: bool,
    updated_at: String,
    created_at: String,
    author: Option<Author>,
    subject_state: Option<String>,
    draft: Option<bool>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Author {
    login: String,
    avatar_url: String,
}

// ── Poller state ────────────────────────────────────────────────

pub struct Poller {
    client: reqwest::Client,
    inner: Mutex<PollerInner>,
    /// URL to open when the app is next activated (e.g. by a notification
    /// click), if that activation should route to a single item instead of
    /// just focusing the window. Guarded separately from `inner` (a tokio
    /// mutex) since it's read from a synchronous, non-async callback.
    pending_click_url: std::sync::Mutex<Option<String>>,
}

struct PollerInner {
    known_ids: HashSet<String>,
    first_run: bool,
    summary_buffer: Vec<UnifiedNotification>,
    last_summary_flush: std::time::Instant,
    task_handle: Option<tokio::task::JoinHandle<()>>,
    /// `Last-Modified` value from the previous GitHub notifications response,
    /// replayed as `If-Modified-Since` so unchanged polls return 304.
    gh_last_modified: Option<String>,
    /// Normalized GitHub notifications from the previous poll, reused verbatim
    /// on a 304 so no detail requests are re-issued.
    gh_last_results: Vec<UnifiedNotification>,
    /// Detail-request results keyed by `(id, updated_at)`, so unchanged
    /// notifications skip their detail fetch on the next poll.
    gh_detail_cache: HashMap<(String, String), CachedDetail>,
    /// Normalized GitLab notifications from the previous poll, reused on a
    /// failed fetch (network error, non-2xx status, malformed JSON, or an
    /// unresolved Keychain token) so a transient failure doesn't wipe the
    /// displayed list. Updated only after a successful fetch.
    gl_last_results: Vec<UnifiedNotification>,
    /// Fingerprint (`username@base_url`) of the GitLab config that produced
    /// `gl_last_results`. Reconnecting with a different account or instance
    /// changes this before any fetch has run under the new identity, so a
    /// subsequent failure clears the stale cache instead of resurfacing the
    /// previous identity's notifications.
    gl_last_identity: Option<String>,
    /// When GitHub reports a rate limit, the earliest instant the next poll may
    /// run. The poll loop waits at least until this point.
    backoff_until: Option<std::time::Instant>,
    /// Fingerprint of the last emitted result set, used to skip re-emitting an
    /// unchanged list to the frontend.
    last_emit_fingerprint: Option<u64>,
}

impl Poller {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .user_agent("Beacon")
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("http client"),
            inner: Mutex::new(PollerInner {
                known_ids: HashSet::new(),
                first_run: true,
                summary_buffer: Vec::new(),
                last_summary_flush: std::time::Instant::now(),
                task_handle: None,
                gh_last_modified: None,
                gh_last_results: Vec::new(),
                gh_detail_cache: HashMap::new(),
                gl_last_results: Vec::new(),
                gl_last_identity: None,
                backoff_until: None,
                last_emit_fingerprint: None,
            }),
            pending_click_url: std::sync::Mutex::new(None),
        }
    }

    /// Sets (or clears) the URL that a subsequent app activation should open,
    /// rather than just focusing the window. Non-`http(s)` URLs are dropped.
    fn set_pending_click_url(&self, url: Option<String>) {
        let url = url.filter(|u| u.starts_with("https://") || u.starts_with("http://"));
        *self.pending_click_url.lock().unwrap() = url;
    }

    /// Reads and clears the pending click URL, if any, so it's only acted on once.
    pub fn take_pending_click_url(&self) -> Option<String> {
        self.pending_click_url.lock().unwrap().take()
    }
}

// ── Store helpers ───────────────────────────────────────────────

fn read_store(app: &AppHandle) -> (Option<GitHubConfig>, Option<GitLabConfig>, Settings) {
    let Ok(store) = app.store("settings.json") else {
        return (None, None, Settings::default());
    };
    let gh = store
        .get("github-config")
        .and_then(|v| serde_json::from_value(v).ok());
    let gl = store
        .get("gitlab-config")
        .and_then(|v| serde_json::from_value(v).ok());
    let settings = store
        .get("settings")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    (gh, gl, settings)
}

pub(crate) fn github_is_configured(app: &AppHandle) -> bool {
    read_store(app).0.is_some()
}

pub(crate) fn gitlab_is_configured(app: &AppHandle) -> bool {
    read_store(app).1.is_some()
}

/// A config's readiness to be polled, once its token has been resolved
/// against the Keychain. Kept distinct from a plain `Option` so a transient
/// Keychain failure (denied prompt, locked keychain) can be told apart from
/// "never configured" at the call site — see `do_poll`, where the two must
/// not be handled the same way: the former keeps the previously fetched
/// results on screen, the latter clears them.
enum TokenReady<C> {
    NotConfigured,
    Unavailable,
    Ready(C),
}

/// Resolves `config.token` from the Keychain. Runs the actual Keychain call
/// via `spawn_blocking` since it can show a modal authorization prompt
/// (denied item, or every launch of an unsigned/ad-hoc dev build) and must
/// not stall the poll loop's async task while that's up.
async fn resolve_github(config: Option<GitHubConfig>) -> TokenReady<GitHubConfig> {
    let Some(config) = config else {
        return TokenReady::NotConfigured;
    };
    if config.keychain_account.is_empty() {
        return TokenReady::Unavailable;
    }
    let account = config.keychain_account.clone();
    let resolved = tauri::async_runtime::spawn_blocking(move || {
        crate::keychain::get_token("github", &account)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();

    match resolved {
        Some(token) => TokenReady::Ready(GitHubConfig { token, ..config }),
        None => TokenReady::Unavailable,
    }
}

/// GitLab counterpart of `resolve_github`. Kept as a separate, near-identical
/// function rather than a shared generic: the two config types differ and
/// there are only these two call sites.
async fn resolve_gitlab(config: Option<GitLabConfig>) -> TokenReady<GitLabConfig> {
    let Some(config) = config else {
        return TokenReady::NotConfigured;
    };
    if config.keychain_account.is_empty() {
        return TokenReady::Unavailable;
    }
    let account = config.keychain_account.clone();
    let resolved = tauri::async_runtime::spawn_blocking(move || {
        crate::keychain::get_token("gitlab", &account)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();

    match resolved {
        Some(token) => TokenReady::Ready(GitLabConfig { token, ..config }),
        None => TokenReady::Unavailable,
    }
}

// ── GitHub fetching ─────────────────────────────────────────────

fn gh_type(t: &str) -> &str {
    match t {
        "Issue" => "issue",
        "PullRequest" => "pull_request",
        "Release" => "release",
        "Discussion" => "discussion",
        _ => "other",
    }
}

fn gh_url(n: &GHNotification) -> String {
    if let Some(ref api_url) = n.subject.url {
        if let Some((prefix, num)) = api_url.rsplit_once('/') {
            if num.chars().all(|c| c.is_ascii_digit()) {
                if let Some((_, seg)) = prefix.rsplit_once('/') {
                    let base = &n.repository.html_url;
                    match seg {
                        "pulls" => return format!("{base}/pull/{num}"),
                        "issues" => return format!("{base}/issues/{num}"),
                        "releases" => return format!("{base}/releases"),
                        "discussions" => return format!("{base}/discussions/{num}"),
                        _ => {}
                    }
                }
            }
            // Commits use a SHA (hex), not a numeric ID
            if num.chars().all(|c| c.is_ascii_hexdigit()) && num.len() >= 7 {
                if let Some((_, seg)) = prefix.rsplit_once('/') {
                    if seg == "commits" {
                        return format!("{}/commit/{num}", n.repository.html_url);
                    }
                }
            }
        }
    }
    // Type-based fallback when no subject URL is available
    let base = &n.repository.html_url;
    match n.subject.subject_type.as_str() {
        "CheckSuite" => format!("{base}/actions"),
        "Release" => format!("{base}/releases"),
        "Discussion" => format!("{base}/discussions"),
        _ => base.clone(),
    }
}

async fn gh_detail(client: &reqwest::Client, url: &str, token: &str) -> Option<GHDetail> {
    let resp = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => match r.json::<GHDetail>().await {
            Ok(d) => Some(d),
            Err(e) => {
                crate::debug_log::error(
                    "github",
                    &format!("detail JSON parse failed for {url}: {e}"),
                );
                None
            }
        },
        Ok(r) => {
            crate::debug_log::warn(
                "github",
                &format!("detail fetch {} returned {}", url, r.status()),
            );
            detail_status_is_final(r.status()).then(GHDetail::default)
        }
        Err(e) => {
            crate::debug_log::error("github", &format!("detail fetch failed for {url}: {e}"));
            None
        }
    }
}

/// A deleted or inaccessible subject answers the same way on every retry, so
/// the empty fallback is cached instead of refetching the list on each poll.
fn detail_status_is_final(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
    )
}

/// Maps a detail response to the cached shape. The flag is `false` when the
/// fetch failed: the empty fallback is still shown but must not be cached,
/// otherwise it sticks until the notification's `updated_at` changes.
fn detail_outcome(fetched: Option<GHDetail>) -> (CachedDetail, bool) {
    let cacheable = fetched.is_some();
    let raw = fetched.unwrap_or_default();
    let author = raw.user.map(|u| Author {
        login: u.login,
        avatar_url: u.avatar_url,
    });
    let state = match (raw.state.as_deref(), raw.merged) {
        (Some("closed"), true) => Some("merged".into()),
        (Some("closed"), false) => Some("closed".into()),
        (Some("open"), _) => Some("open".into()),
        _ => None,
    };
    let detail = CachedDetail {
        author,
        state,
        html_url: raw.html_url,
        draft: raw.draft,
    };
    (detail, cacheable)
}

fn thirty_days_ago_iso() -> String {
    let then = time::OffsetDateTime::now_utc() - time::Duration::days(30);
    then.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Maximum number of GitHub detail requests issued concurrently per poll.
const MAX_CONCURRENT_DETAIL_FETCHES: usize = 5;

/// Outcome of a GitHub notifications fetch. `NotModified` (HTTP 304) lets the
/// caller reuse the previous poll's results without re-issuing detail requests.
enum GhFetch {
    NotModified,
    RateLimited {
        retry_after: std::time::Duration,
    },
    /// A transient HTTP error or request failure on page 1. The caller keeps
    /// showing the previous results rather than treating this as "no
    /// notifications".
    Failed,
    Modified {
        last_modified: Option<String>,
        items: Vec<UnifiedNotification>,
        detail_cache: HashMap<(String, String), CachedDetail>,
    },
}

/// Upper bound on how long we honor a rate-limit backoff, so a bogus header can
/// never stall polling indefinitely.
const MAX_BACKOFF_SECS: u64 = 3600;

/// Derive how long to wait after a GitHub rate-limit response, from the
/// `Retry-After` (delta seconds) or `X-RateLimit-Reset` (epoch seconds) header,
/// falling back to one minute.
fn rate_limit_backoff(headers: &reqwest::header::HeaderMap) -> std::time::Duration {
    if let Some(secs) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return std::time::Duration::from_secs(secs.min(MAX_BACKOFF_SECS));
    }
    if let Some(reset) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
    {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        if reset > now {
            let wait = (reset - now) as u64;
            return std::time::Duration::from_secs(wait.min(MAX_BACKOFF_SECS));
        }
    }
    std::time::Duration::from_secs(60)
}

/// Distinguish a genuine rate-limit response (429, or 403 with rate-limit
/// headers) from an ordinary 403 such as a revoked token, so only the former
/// triggers a backoff.
fn is_rate_limited(headers: &reqwest::header::HeaderMap) -> bool {
    if headers.contains_key(reqwest::header::RETRY_AFTER) {
        return true;
    }
    headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim() == "0")
}

async fn fetch_github(
    client: &reqwest::Client,
    config: &GitHubConfig,
    if_modified_since: Option<&str>,
    cache: &HashMap<(String, String), CachedDetail>,
) -> GhFetch {
    let since = thirty_days_ago_iso();
    let base_url =
        format!("https://api.github.com/notifications?participating=false&all=false&since={since}");
    crate::debug_log::info("github", &format!("fetching notifications since {since}"));

    const PER_PAGE: u32 = 100;
    const MAX_PAGES: u32 = 5;

    let mut notifications: Vec<GHNotification> = Vec::new();
    let mut last_modified: Option<String> = None;
    let mut page: u32 = 1;

    loop {
        let page_url = format!("{base_url}&per_page={PER_PAGE}&page={page}");
        let mut request = client
            .get(&page_url)
            .header("Authorization", format!("Bearer {}", config.token))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        // Only the first page carries the conditional header; a 304 there means
        // nothing changed and short-circuits the whole poll.
        if page == 1 {
            if let Some(value) = if_modified_since {
                request = request.header(reqwest::header::IF_MODIFIED_SINCE, value);
            }
        }

        let batch: Vec<GHNotification> = match request.send().await {
            Ok(r) if page == 1 && r.status() == reqwest::StatusCode::NOT_MODIFIED => {
                crate::debug_log::info("github", "notifications unchanged (HTTP 304)");
                return GhFetch::NotModified;
            }
            Ok(r)
                if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || (r.status() == reqwest::StatusCode::FORBIDDEN
                        && is_rate_limited(r.headers())) =>
            {
                let retry_after = rate_limit_backoff(r.headers());
                crate::debug_log::warn(
                    "github",
                    &format!(
                        "rate limited (HTTP {}), backing off {}s",
                        r.status(),
                        retry_after.as_secs()
                    ),
                );
                return GhFetch::RateLimited { retry_after };
            }
            Ok(r) if r.status().is_success() => {
                if page == 1 {
                    last_modified = r
                        .headers()
                        .get(reqwest::header::LAST_MODIFIED)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                }
                r.json().await.unwrap_or_default()
            }
            Ok(r) => {
                crate::debug_log::error("github", &format!("API error: HTTP {}", r.status()));
                if page == 1 {
                    return GhFetch::Failed;
                }
                last_modified = None;
                break;
            }
            Err(e) => {
                crate::debug_log::error("github", &format!("request failed: {e}"));
                if page == 1 {
                    return GhFetch::Failed;
                }
                last_modified = None;
                break;
            }
        };

        let is_last = batch.len() < PER_PAGE as usize;
        notifications.extend(batch);
        page += 1;

        if is_last {
            break;
        }
        if page > MAX_PAGES {
            crate::debug_log::warn(
                "github",
                &format!(
                    "reached page cap ({MAX_PAGES}); notifications beyond {} may be omitted",
                    MAX_PAGES * PER_PAGE
                ),
            );
            break;
        }
    }

    crate::debug_log::info(
        "github",
        &format!("received {} notifications total", notifications.len()),
    );

    // Cap concurrent detail requests so a large batch cannot fire dozens of
    // simultaneous requests at GitHub (a known trigger for secondary rate
    // limits). Cache hits do not acquire a permit — only real network fetches.
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DETAIL_FETCHES));
    let mut handles = Vec::with_capacity(notifications.len());
    for n in notifications {
        let key = (n.id.clone(), n.updated_at.clone());
        // Reuse the cached detail when this exact (id, updated_at) was already
        // fetched; only genuinely new or changed notifications hit the network.
        let cached = cache.get(&key).cloned();
        let c = client.clone();
        let token = config.token.clone();
        let username = config.username.clone();
        let semaphore = semaphore.clone();
        handles.push(tokio::spawn(async move {
            let (detail, cacheable) = match cached {
                Some(d) => (d, true),
                None => {
                    let _permit = semaphore.acquire_owned().await;
                    let fetched = match n.subject.url {
                        Some(ref url) => gh_detail(&c, url, &token).await,
                        None => Some(GHDetail::default()),
                    };
                    detail_outcome(fetched)
                }
            };

            // Filter out own notifications, but keep the detail cached so it is
            // not re-fetched next poll.
            let item = if detail.author.as_ref().is_some_and(|a| a.login == username) {
                None
            } else {
                let url = detail.html_url.clone().unwrap_or_else(|| gh_url(&n));
                let draft = if n.subject.subject_type == "PullRequest" {
                    detail.draft
                } else {
                    None
                };
                Some(UnifiedNotification {
                    id: format!("github-{}", n.id),
                    source: "github".into(),
                    kind: gh_type(&n.subject.subject_type).into(),
                    title: n.subject.title.clone(),
                    repository: n.repository.full_name.clone(),
                    url,
                    reason: n.reason.clone(),
                    unread: n.unread,
                    created_at: n.updated_at.clone(),
                    updated_at: n.updated_at.clone(),
                    author: detail.author.clone(),
                    subject_state: detail.state.clone(),
                    draft,
                })
            };
            (key, detail, cacheable, item)
        }));
    }

    let mut results = Vec::new();
    let mut detail_cache: HashMap<(String, String), CachedDetail> = HashMap::new();
    let mut any_failed = false;
    for h in handles {
        if let Ok((key, detail, cacheable, item)) = h.await {
            if cacheable {
                detail_cache.insert(key, detail);
            } else {
                any_failed = true;
            }
            if let Some(n) = item {
                results.push(n);
            }
        }
    }
    // Without a stored timestamp the next poll cannot get a 304, so the failed
    // details are fetched again instead of the degraded results being reused.
    if any_failed {
        last_modified = None;
    }
    GhFetch::Modified {
        last_modified,
        items: results,
        detail_cache,
    }
}

// ── GitLab fetching ─────────────────────────────────────────────

fn gl_type(t: &str) -> &str {
    match t {
        "Issue" => "issue",
        "MergeRequest" => "merge_request",
        "Pipeline" => "pipeline",
        _ => "other",
    }
}

fn gl_reason(action: &str, body: &str) -> String {
    match action {
        "assigned" => "assign",
        "mentioned" | "directly_addressed" => "mention",
        "build_failed" => "ci_activity",
        "marked" | "review_requested" => "review_requested",
        "approval_required" => "approval_requested",
        "approved" => "approved",
        "review_submitted" => {
            if body.trim().is_empty() {
                return "approved".into();
            }
            let l = body.to_lowercase();
            return if l.contains("requested changes") || l.contains("change") {
                "change_requested".into()
            } else {
                "review_submitted".into()
            };
        }
        "change_requested" => "change_requested",
        "unmergeable" => "unmergeable",
        "merge_train_removed" => "merge_train_removed",
        "member_access_requested" => "member_access_requested",
        _ => return action.into(),
    }
    .into()
}

fn gl_state(s: Option<&str>) -> Option<String> {
    match s {
        Some("merged") => Some("merged".into()),
        Some("closed") => Some("closed".into()),
        Some("opened") => Some("open".into()),
        _ => None,
    }
}

fn is_gitlab_draft_title(title: &str) -> bool {
    let trimmed = title.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("draft:") || lower.starts_with("wip:")
}

/// Outcome of a GitLab todos fetch. Unlike GitHub, GitLab has no conditional
/// request or rate-limit signaling here, so this only distinguishes success
/// from every failure mode (network error, non-2xx status, malformed JSON).
/// The caller falls back to the previously cached results on `Failed` rather
/// than treating it as "no notifications".
enum GlFetch {
    Failed,
    Success(Vec<UnifiedNotification>),
}

async fn fetch_gitlab(client: &reqwest::Client, config: &GitLabConfig) -> GlFetch {
    let base = config.base_url.trim_end_matches('/');
    let mut items: Vec<GLTodo> = Vec::new();
    let mut page: u32 = 1;
    const PER_PAGE: u32 = 100;
    const MAX_PAGES: u32 = 1;

    crate::debug_log::info("gitlab", &format!("fetching todos from {base}"));

    loop {
        let url = format!("{base}/api/v4/todos?state=pending&per_page={PER_PAGE}&page={page}");
        let resp = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", config.token))
            .send()
            .await;

        let batch: Vec<GLTodo> = match resp {
            Ok(r) if r.status().is_success() => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                // Parse each todo individually so one malformed entry doesn't
                // discard the entire page.
                match serde_json::from_str::<Vec<serde_json::Value>>(&body) {
                    Ok(raw_items) => {
                        let mut parsed = Vec::with_capacity(raw_items.len());
                        let mut skipped = 0u32;
                        for raw in raw_items {
                            match serde_json::from_value::<GLTodo>(raw) {
                                Ok(todo) => parsed.push(todo),
                                Err(e) => {
                                    skipped += 1;
                                    crate::debug_log::warn(
                                        "gitlab",
                                        &format!("skipped malformed todo: {e}"),
                                    );
                                }
                            }
                        }
                        crate::debug_log::info(
                            "gitlab",
                            &format!(
                                "page {page}: parsed {} todos, skipped {} (HTTP {})",
                                parsed.len(),
                                skipped,
                                status
                            ),
                        );
                        parsed
                    }
                    Err(e) => {
                        crate::debug_log::error("gitlab", &format!("JSON array parse failed: {e}"));
                        return GlFetch::Failed;
                    }
                }
            }
            Ok(r) => {
                crate::debug_log::error("gitlab", &format!("API error: HTTP {}", r.status()));
                return GlFetch::Failed;
            }
            Err(e) => {
                crate::debug_log::error("gitlab", &format!("request failed: {e}"));
                return GlFetch::Failed;
            }
        };

        let is_last = batch.len() < PER_PAGE as usize;
        items.extend(batch);
        page += 1;

        if is_last || page > MAX_PAGES {
            break;
        }
    }

    let results = items
        .into_iter()
        .filter(|t| t.author.username != config.username)
        .map(|t| {
            // Use the latest of todo.updated_at and target.updated_at so the
            // displayed time reflects the most recent MR activity, not just
            // when the todo was originally created.
            let effective_updated = match &t.target.updated_at {
                Some(target_ts) if target_ts.as_str() > t.updated_at.as_str() => target_ts.clone(),
                _ => t.updated_at,
            };
            let draft = if t.target_type == "MergeRequest" {
                let title = t.target.title.trim();
                if title.is_empty() {
                    None
                } else {
                    Some(is_gitlab_draft_title(title))
                }
            } else {
                None
            };
            UnifiedNotification {
                id: format!("gitlab-{}", t.id),
                source: "gitlab".into(),
                kind: gl_type(&t.target_type).into(),
                title: t.target.title,
                repository: t.project.path_with_namespace,
                url: t.target_url,
                reason: gl_reason(&t.action_name, &t.body),
                unread: t.state == "pending",
                updated_at: effective_updated,
                created_at: t.created_at,
                author: Some(Author {
                    login: t.author.username,
                    avatar_url: t.author.avatar_url,
                }),
                subject_state: gl_state(t.target.state.as_deref()),
                draft,
            }
        })
        .collect();

    GlFetch::Success(results)
}

/// Applies a GitLab fetch outcome against the cached results: `None` (not
/// configured) clears the cache, `Failed` (including an unresolved Keychain
/// token) returns the cache untouched, and `Success` refreshes it. Mirrors
/// how `do_poll` handles `GhFetch`, kept as its own function so the caching
/// behavior is testable without a real HTTP fetch.
///
/// `identity` is the `username@base_url` fingerprint of the config used this
/// cycle (`None` when not configured). When it differs from the identity
/// that produced the cached results — reconnecting with a different account
/// or a different self-hosted instance — the stale cache is dropped first,
/// so a `Failed` fetch right after reconnecting can't resurface the
/// previous identity's notifications.
fn apply_gl_fetch(
    inner: &mut PollerInner,
    identity: Option<String>,
    fetch: Option<GlFetch>,
) -> Vec<UnifiedNotification> {
    if inner.gl_last_identity != identity {
        inner.gl_last_results = Vec::new();
        inner.gl_last_identity = identity;
    }

    match fetch {
        None => {
            inner.gl_last_results = Vec::new();
            Vec::new()
        }
        Some(GlFetch::Failed) => inner.gl_last_results.clone(),
        Some(GlFetch::Success(items)) => {
            inner.gl_last_results = items.clone();
            items
        }
    }
}

// ── Desktop notifications ───────────────────────────────────────

fn send_native(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Returns `url()` when `count` is exactly 1, so a batch of one item can be
/// remembered for click-through while a batch of several is not.
fn single_click_url(count: usize, url: impl FnOnce() -> String) -> Option<String> {
    (count == 1).then(url)
}

fn process_new(
    app: &AppHandle,
    poller: &Poller,
    inner: &mut PollerInner,
    items: &[UnifiedNotification],
    settings: &Settings,
) {
    if settings.notify_mode == NotifyMode::Disabled {
        poller.set_pending_click_url(None);
        return;
    }

    let unread: Vec<&UnifiedNotification> = items.iter().filter(|n| n.unread).collect();

    if inner.first_run {
        inner.known_ids = unread.iter().map(|n| n.id.clone()).collect();
        inner.first_run = false;
        return;
    }

    let new_items: Vec<&UnifiedNotification> = unread
        .iter()
        .filter(|n| !inner.known_ids.contains(&n.id))
        .copied()
        .collect();

    // Accumulate known IDs — only remove IDs no longer present in the full item list
    let current_ids: HashSet<String> = items.iter().map(|n| n.id.clone()).collect();
    inner.known_ids.retain(|id| current_ids.contains(id));
    inner.known_ids.extend(unread.iter().map(|n| n.id.clone()));

    if new_items.is_empty() {
        return;
    }

    match settings.notify_mode {
        NotifyMode::Instant => {
            if new_items.len() == 1 {
                send_native(app, &new_items[0].repository, &new_items[0].title);
            } else {
                send_native(
                    app,
                    "Beacon",
                    &format!("{} new notifications", new_items.len()),
                );
            }
            poller.set_pending_click_url(single_click_url(new_items.len(), || {
                new_items[0].url.clone()
            }));
        }
        NotifyMode::Summary => {
            inner
                .summary_buffer
                .extend(new_items.iter().map(|n| (*n).clone()));

            let interval = std::time::Duration::from_secs(settings.notify_summary_minutes * 60);
            if inner.last_summary_flush.elapsed() >= interval && !inner.summary_buffer.is_empty() {
                let count = inner.summary_buffer.len();
                let repos: HashSet<&str> = inner
                    .summary_buffer
                    .iter()
                    .map(|n| n.repository.as_str())
                    .collect();
                let body = if repos.len() <= 3 {
                    let list: Vec<_> = repos.into_iter().collect();
                    format!("{count} new in {}", list.join(", "))
                } else {
                    format!("{count} new across {} projects", repos.len())
                };
                send_native(app, "Beacon", &body);
                poller.set_pending_click_url(single_click_url(count, || {
                    inner.summary_buffer[0].url.clone()
                }));
                inner.summary_buffer.clear();
                inner.last_summary_flush = std::time::Instant::now();
            }
        }
        NotifyMode::Disabled => {}
    }
}

// ── Core poll ───────────────────────────────────────────────────

/// Fingerprint of the display-relevant fields of a result set. Two polls that
/// produce the same fingerprint render identically, so the second emit can be
/// skipped.
fn results_fingerprint(items: &[UnifiedNotification]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    items.len().hash(&mut hasher);
    for n in items {
        n.id.hash(&mut hasher);
        n.updated_at.hash(&mut hasher);
        n.unread.hash(&mut hasher);
        n.title.hash(&mut hasher);
        n.url.hash(&mut hasher);
        n.reason.hash(&mut hasher);
        n.subject_state.hash(&mut hasher);
        n.draft.hash(&mut hasher);
    }
    hasher.finish()
}

async fn do_poll(app: &AppHandle, force_emit: bool) {
    let poller = app.state::<Arc<Poller>>();
    let (gh_config, gl_config, settings) = read_store(app);

    // Sync the debug-log enabled flag from the settings store
    crate::debug_log::set_enabled(settings.debug_log);

    crate::debug_log::info("poll", "starting poll cycle");
    crate::debug_log::info(
        "poll",
        &format!(
            "config: github={}, gitlab={}, interval={}s",
            gh_config.is_some(),
            gl_config.is_some(),
            settings.polling_interval
        ),
    );

    let (if_modified_since, detail_cache) = {
        let inner = poller.inner.lock().await;
        (
            inner.gh_last_modified.clone(),
            inner.gh_detail_cache.clone(),
        )
    };

    let gl_identity = gl_config
        .as_ref()
        .map(|c| format!("{}@{}", c.username, c.base_url));

    let (gh_ready, gl_ready) = tokio::join!(resolve_github(gh_config), resolve_gitlab(gl_config));
    if matches!(gh_ready, TokenReady::Unavailable) {
        crate::debug_log::warn("github", "configured but token unavailable this cycle");
    }
    if matches!(gl_ready, TokenReady::Unavailable) {
        crate::debug_log::warn("gitlab", "configured but token unavailable this cycle");
    }

    let (gh_fetch, gl_fetch) = tokio::join!(
        async {
            match &gh_ready {
                TokenReady::NotConfigured => None,
                // Configured, but the Keychain didn't yield a token this
                // cycle — behave like a transient API failure (keep the
                // previously fetched results) rather than "not configured"
                // (which clears them).
                TokenReady::Unavailable => Some(GhFetch::Failed),
                TokenReady::Ready(c) => Some(
                    fetch_github(
                        &poller.client,
                        c,
                        if_modified_since.as_deref(),
                        &detail_cache,
                    )
                    .await,
                ),
            }
        },
        async {
            match &gl_ready {
                TokenReady::NotConfigured => None,
                // Same reasoning as the GitHub branch above: an unresolved
                // token this cycle is a transient failure, not "not
                // configured", so the previous results are kept.
                TokenReady::Unavailable => Some(GlFetch::Failed),
                TokenReady::Ready(c) => Some(fetch_gitlab(&poller.client, c).await),
            }
        }
    );

    let (results, unread, should_emit) = {
        let mut inner = poller.inner.lock().await;

        let gh = match gh_fetch {
            // GitHub not configured — drop any cached results.
            None => {
                inner.gh_last_modified = None;
                inner.gh_last_results = Vec::new();
                inner.gh_detail_cache = HashMap::new();
                inner.backoff_until = None;
                Vec::new()
            }
            // Rate limited: keep showing the previous results and defer the
            // next poll until the backoff window elapses.
            Some(GhFetch::RateLimited { retry_after }) => {
                inner.backoff_until = Some(std::time::Instant::now() + retry_after);
                inner.gh_last_results.clone()
            }
            // Transient error: keep showing the previous results and retry on
            // the next regular poll.
            Some(GhFetch::Failed) => inner.gh_last_results.clone(),
            Some(GhFetch::NotModified) => {
                inner.backoff_until = None;
                inner.gh_last_results.clone()
            }
            Some(GhFetch::Modified {
                last_modified,
                items,
                detail_cache,
            }) => {
                inner.gh_last_modified = last_modified;
                inner.gh_last_results = items.clone();
                inner.gh_detail_cache = detail_cache;
                inner.backoff_until = None;
                items
            }
        };

        let gl = apply_gl_fetch(&mut inner, gl_identity, gl_fetch);

        let mut results = Vec::with_capacity(gh.len() + gl.len());
        results.extend(gh);
        results.extend(gl);
        results.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

        let unread = results.iter().filter(|n| n.unread).count() as u32;
        crate::debug_log::info(
            "poll",
            &format!("poll complete: {} total, {} unread", results.len(), unread),
        );

        process_new(app, &poller, &mut inner, &results, &settings);

        // Skip re-emitting an unchanged list to the frontend (unless the caller
        // forces it, e.g. a manual refresh or the initial load).
        let fingerprint = results_fingerprint(&results);
        let should_emit = force_emit || inner.last_emit_fingerprint != Some(fingerprint);
        inner.last_emit_fingerprint = Some(fingerprint);

        (results, unread, should_emit)
    };

    // Only touch the tray alongside an emit. `unread` is the raw API count and
    // knows nothing about locally-read IDs or mute rules, so the frontend
    // corrects it via `update_badge` as soon as it receives the list. Updating
    // the tray on every poll instead would resurrect the indicator for
    // notifications the user can no longer see, with no emit following to undo
    // it — leaving it stuck on until something else changed.
    if should_emit {
        let _ = crate::update_tray_icon(
            app,
            unread,
            &settings.badge_mode,
            &settings.indicator_mode,
            &settings.indicator_color,
        );
        let _ = app.emit("notifications-updated", &results);
    } else {
        crate::debug_log::info("poll", "results unchanged, skipping frontend emit");
    }
}

// ── Poll loop ───────────────────────────────────────────────────

fn spawn_loop(app: AppHandle) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Force the initial emit so the frontend is populated on startup.
        do_poll(&app, true).await;

        loop {
            let (_, _, settings) = read_store(&app);
            let interval = std::time::Duration::from_secs(settings.polling_interval);
            // Wait at least the configured interval, but longer if GitHub asked
            // us to back off after a rate limit.
            let backoff = {
                let poller = app.state::<Arc<Poller>>();
                let inner = poller.inner.lock().await;
                inner
                    .backoff_until
                    .and_then(|t| t.checked_duration_since(std::time::Instant::now()))
                    .unwrap_or_default()
            };
            tokio::time::sleep(interval.max(backoff)).await;
            do_poll(&app, false).await;
        }
    })
}

// ── Tauri commands ──────────────────────────────────────────────

#[tauri::command]
pub async fn start_polling(app: AppHandle) -> Result<(), String> {
    let poller = app.state::<Arc<Poller>>();
    let mut inner = poller.inner.lock().await;

    if let Some(h) = inner.task_handle.take() {
        h.abort();
    }

    inner.known_ids.clear();
    inner.first_run = true;
    inner.summary_buffer.clear();
    inner.last_summary_flush = std::time::Instant::now();
    inner.gh_last_modified = None;
    inner.gh_last_results = Vec::new();
    inner.gh_detail_cache = HashMap::new();
    inner.gl_last_results = Vec::new();
    inner.gl_last_identity = None;
    inner.backoff_until = None;
    inner.last_emit_fingerprint = None;

    inner.task_handle = Some(spawn_loop(app.clone()));
    Ok(())
}

#[tauri::command]
pub async fn stop_polling(app: AppHandle) -> Result<(), String> {
    let poller = app.state::<Arc<Poller>>();
    let mut inner = poller.inner.lock().await;
    if let Some(h) = inner.task_handle.take() {
        h.abort();
    }
    Ok(())
}

#[tauri::command]
pub async fn trigger_poll(app: AppHandle) -> Result<(), String> {
    // A manual refresh always emits so the requesting frontend gets fresh data.
    do_poll(&app, true).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── GitHub type mapping ──────────────────────────────────────

    #[test]
    fn gh_type_maps_known_types() {
        assert_eq!(gh_type("Issue"), "issue");
        assert_eq!(gh_type("PullRequest"), "pull_request");
        assert_eq!(gh_type("Release"), "release");
        assert_eq!(gh_type("Discussion"), "discussion");
    }

    #[test]
    fn gh_type_defaults_to_other() {
        assert_eq!(gh_type("CheckSuite"), "other");
        assert_eq!(gh_type(""), "other");
    }

    // ── GitHub detail cache decision ─────────────────────────────

    #[test]
    fn detail_outcome_caches_successful_fetch() {
        let raw = GHDetail {
            html_url: Some("https://github.com/o/r/pull/1".into()),
            state: Some("closed".into()),
            merged: true,
            draft: Some(false),
            user: Some(GHUser {
                login: "octo".into(),
                avatar_url: "https://avatar".into(),
            }),
        };
        let (detail, cacheable) = detail_outcome(Some(raw));
        assert!(cacheable);
        assert_eq!(detail.state.as_deref(), Some("merged"));
        assert_eq!(detail.author.map(|a| a.login), Some("octo".to_string()));
    }

    #[test]
    fn detail_outcome_does_not_cache_failed_fetch() {
        let (detail, cacheable) = detail_outcome(None);
        assert!(!cacheable);
        assert!(detail.author.is_none());
        assert!(detail.state.is_none());
        assert!(detail.html_url.is_none());
    }

    #[test]
    fn detail_outcome_caches_empty_detail_without_subject_url() {
        let (_, cacheable) = detail_outcome(Some(GHDetail::default()));
        assert!(cacheable);
    }

    #[test]
    fn detail_status_is_final_only_for_missing_subjects() {
        assert!(detail_status_is_final(reqwest::StatusCode::NOT_FOUND));
        assert!(detail_status_is_final(reqwest::StatusCode::GONE));
        assert!(!detail_status_is_final(reqwest::StatusCode::FORBIDDEN));
        assert!(!detail_status_is_final(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(!detail_status_is_final(reqwest::StatusCode::BAD_GATEWAY));
    }

    // ── GitHub URL construction ──────────────────────────────────

    fn make_gh_notification(subject_url: Option<&str>) -> GHNotification {
        make_gh_notification_typed(subject_url, "PullRequest")
    }

    fn make_gh_notification_typed(subject_url: Option<&str>, subject_type: &str) -> GHNotification {
        GHNotification {
            id: "1".into(),
            unread: true,
            reason: "review_requested".into(),
            updated_at: "2026-03-17T12:00:00Z".into(),
            subject: GHSubject {
                title: "Test".into(),
                url: subject_url.map(Into::into),
                subject_type: subject_type.into(),
            },
            repository: GHRepo {
                full_name: "owner/repo".into(),
                html_url: "https://github.com/owner/repo".into(),
            },
        }
    }

    #[test]
    fn gh_url_converts_pulls_api_to_html() {
        let n = make_gh_notification(Some("https://api.github.com/repos/owner/repo/pulls/42"));
        assert_eq!(gh_url(&n), "https://github.com/owner/repo/pull/42");
    }

    #[test]
    fn gh_url_converts_issues_api_to_html() {
        let n = make_gh_notification(Some("https://api.github.com/repos/owner/repo/issues/7"));
        assert_eq!(gh_url(&n), "https://github.com/owner/repo/issues/7");
    }

    #[test]
    fn gh_url_converts_releases_api_to_html() {
        let n = make_gh_notification(Some("https://api.github.com/repos/owner/repo/releases/99"));
        assert_eq!(gh_url(&n), "https://github.com/owner/repo/releases");
    }

    #[test]
    fn gh_url_converts_discussions_api_to_html() {
        let n = make_gh_notification(Some(
            "https://api.github.com/repos/owner/repo/discussions/15",
        ));
        assert_eq!(gh_url(&n), "https://github.com/owner/repo/discussions/15");
    }

    #[test]
    fn gh_url_converts_commits_api_to_html() {
        let n = make_gh_notification(Some(
            "https://api.github.com/repos/owner/repo/commits/abc123def456",
        ));
        assert_eq!(
            gh_url(&n),
            "https://github.com/owner/repo/commit/abc123def456"
        );
    }

    #[test]
    fn gh_url_check_suite_without_subject_url_links_to_actions() {
        let n = make_gh_notification_typed(None, "CheckSuite");
        assert_eq!(gh_url(&n), "https://github.com/owner/repo/actions");
    }

    #[test]
    fn gh_url_release_without_subject_url_links_to_releases() {
        let n = make_gh_notification_typed(None, "Release");
        assert_eq!(gh_url(&n), "https://github.com/owner/repo/releases");
    }

    #[test]
    fn gh_url_falls_back_to_repo_url() {
        let n = make_gh_notification(None);
        assert_eq!(gh_url(&n), "https://github.com/owner/repo");
    }

    // ── GitLab type mapping ──────────────────────────────────────

    #[test]
    fn gl_type_maps_known_types() {
        assert_eq!(gl_type("Issue"), "issue");
        assert_eq!(gl_type("MergeRequest"), "merge_request");
        assert_eq!(gl_type("Pipeline"), "pipeline");
    }

    #[test]
    fn gl_type_defaults_to_other() {
        assert_eq!(gl_type("Epic"), "other");
    }

    // ── GitLab reason mapping ────────────────────────────────────

    #[test]
    fn gl_reason_maps_common_actions() {
        assert_eq!(gl_reason("assigned", ""), "assign");
        assert_eq!(gl_reason("mentioned", ""), "mention");
        assert_eq!(gl_reason("directly_addressed", ""), "mention");
        assert_eq!(gl_reason("build_failed", ""), "ci_activity");
        assert_eq!(gl_reason("review_requested", ""), "review_requested");
        assert_eq!(gl_reason("approval_required", ""), "approval_requested");
        assert_eq!(gl_reason("approved", ""), "approved");
        assert_eq!(gl_reason("unmergeable", ""), "unmergeable");
    }

    #[test]
    fn gl_reason_review_submitted_empty_body() {
        assert_eq!(gl_reason("review_submitted", ""), "approved");
        assert_eq!(gl_reason("review_submitted", "  "), "approved");
    }

    #[test]
    fn gl_reason_review_submitted_with_changes() {
        assert_eq!(
            gl_reason("review_submitted", "Requested changes on line 5"),
            "change_requested"
        );
    }

    #[test]
    fn gl_reason_review_submitted_with_comment() {
        assert_eq!(
            gl_reason("review_submitted", "Looks good overall"),
            "review_submitted"
        );
    }

    #[test]
    fn gl_reason_passes_through_unknown() {
        assert_eq!(gl_reason("some_new_action", ""), "some_new_action");
    }

    // ── GitLab state mapping ─────────────────────────────────────

    #[test]
    fn gl_state_maps_known_states() {
        assert_eq!(gl_state(Some("merged")), Some("merged".into()));
        assert_eq!(gl_state(Some("closed")), Some("closed".into()));
        assert_eq!(gl_state(Some("opened")), Some("open".into()));
    }

    #[test]
    fn gl_state_returns_none_for_unknown() {
        assert_eq!(gl_state(None), None);
        assert_eq!(gl_state(Some("locked")), None);
    }

    // ── GitLab draft title detection ──────────────────────────────

    #[test]
    fn is_gitlab_draft_title_recognises_draft_prefix() {
        assert!(is_gitlab_draft_title("Draft: add foo"));
        assert!(is_gitlab_draft_title("draft: add foo"));
        assert!(is_gitlab_draft_title("DRAFT: add foo"));
    }

    #[test]
    fn is_gitlab_draft_title_recognises_wip_prefix() {
        assert!(is_gitlab_draft_title("WIP: refactor bar"));
        assert!(is_gitlab_draft_title("wip: refactor bar"));
    }

    #[test]
    fn is_gitlab_draft_title_tolerates_leading_whitespace() {
        assert!(is_gitlab_draft_title("   Draft: trim me"));
        assert!(is_gitlab_draft_title("\tWIP: tab me"));
    }

    #[test]
    fn is_gitlab_draft_title_rejects_non_prefixed_titles() {
        assert!(!is_gitlab_draft_title("Drafting a release"));
        assert!(!is_gitlab_draft_title("WIPing the floor"));
        assert!(!is_gitlab_draft_title("Add Draft: to title middle"));
        assert!(!is_gitlab_draft_title(""));
    }

    // ── Rate-limit backoff ───────────────────────────────────────

    use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};

    #[test]
    fn rate_limit_backoff_reads_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(
            rate_limit_backoff(&headers),
            std::time::Duration::from_secs(120)
        );
    }

    #[test]
    fn rate_limit_backoff_caps_at_max() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("99999"));
        assert_eq!(
            rate_limit_backoff(&headers),
            std::time::Duration::from_secs(MAX_BACKOFF_SECS)
        );
    }

    #[test]
    fn rate_limit_backoff_defaults_to_one_minute() {
        assert_eq!(
            rate_limit_backoff(&HeaderMap::new()),
            std::time::Duration::from_secs(60)
        );
    }

    #[test]
    fn rate_limit_backoff_ignores_reset_in_the_past() {
        let mut headers = HeaderMap::new();
        // Epoch 100 is decades in the past, so the reset header is ignored.
        headers.insert(
            HeaderName::from_static("x-ratelimit-reset"),
            HeaderValue::from_static("100"),
        );
        assert_eq!(
            rate_limit_backoff(&headers),
            std::time::Duration::from_secs(60)
        );
    }

    #[test]
    fn is_rate_limited_detects_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("30"));
        assert!(is_rate_limited(&headers));
    }

    #[test]
    fn is_rate_limited_detects_zero_remaining() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("0"),
        );
        assert!(is_rate_limited(&headers));
    }

    #[test]
    fn is_rate_limited_false_for_ordinary_forbidden() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("42"),
        );
        assert!(!is_rate_limited(&headers));
        assert!(!is_rate_limited(&HeaderMap::new()));
    }

    // ── Result fingerprint ───────────────────────────────────────

    fn make_unified(id: &str, unread: bool) -> UnifiedNotification {
        UnifiedNotification {
            id: id.into(),
            source: "github".into(),
            kind: "pull_request".into(),
            title: "Test".into(),
            repository: "owner/repo".into(),
            url: "https://github.com/owner/repo/pull/1".into(),
            reason: "review_requested".into(),
            unread,
            updated_at: "2026-03-17T12:00:00Z".into(),
            created_at: "2026-03-17T12:00:00Z".into(),
            author: None,
            subject_state: Some("open".into()),
            draft: Some(false),
        }
    }

    #[test]
    fn fingerprint_is_stable_for_identical_lists() {
        let a = vec![
            make_unified("github-1", true),
            make_unified("github-2", false),
        ];
        let b = vec![
            make_unified("github-1", true),
            make_unified("github-2", false),
        ];
        assert_eq!(results_fingerprint(&a), results_fingerprint(&b));
    }

    #[test]
    fn fingerprint_changes_when_unread_flips() {
        let a = vec![make_unified("github-1", true)];
        let b = vec![make_unified("github-1", false)];
        assert_ne!(results_fingerprint(&a), results_fingerprint(&b));
    }

    #[test]
    fn fingerprint_changes_when_item_added() {
        let a = vec![make_unified("github-1", true)];
        let b = vec![
            make_unified("github-1", true),
            make_unified("github-2", true),
        ];
        assert_ne!(results_fingerprint(&a), results_fingerprint(&b));
    }

    #[test]
    fn fingerprint_of_empty_list_is_stable() {
        assert_eq!(results_fingerprint(&[]), results_fingerprint(&[]));
    }

    // ── Notification click-through target ──────────────────────────

    #[test]
    fn single_click_url_returns_url_for_exactly_one() {
        assert_eq!(
            single_click_url(1, || "https://example.com/pr/1".to_string()),
            Some("https://example.com/pr/1".to_string())
        );
    }

    #[test]
    fn single_click_url_is_none_for_zero_or_many() {
        assert_eq!(single_click_url(0, || "unused".to_string()), None);
        assert_eq!(single_click_url(2, || "unused".to_string()), None);
    }

    #[test]
    fn pending_click_url_round_trips_and_clears_on_take() {
        let poller = Poller::new();
        assert_eq!(poller.take_pending_click_url(), None);

        poller.set_pending_click_url(Some("https://example.com/pr/1".to_string()));
        assert_eq!(
            poller.take_pending_click_url(),
            Some("https://example.com/pr/1".to_string())
        );
        // Consumed — a second read finds nothing to act on.
        assert_eq!(poller.take_pending_click_url(), None);
    }

    #[test]
    fn pending_click_url_rejects_non_http_schemes() {
        let poller = Poller::new();
        poller.set_pending_click_url(Some("file:///etc/passwd".to_string()));
        assert_eq!(poller.take_pending_click_url(), None);

        poller.set_pending_click_url(Some("javascript:alert(1)".to_string()));
        assert_eq!(poller.take_pending_click_url(), None);
    }

    // ── GitLab result caching ────────────────────────────────────

    fn make_gl_unified(id: &str) -> UnifiedNotification {
        UnifiedNotification {
            id: id.into(),
            source: "gitlab".into(),
            kind: "merge_request".into(),
            title: "Test MR".into(),
            repository: "group/project".into(),
            url: "https://gitlab.example.com/group/project/-/merge_requests/1".into(),
            reason: "assign".into(),
            unread: true,
            updated_at: "2026-03-17T12:00:00Z".into(),
            created_at: "2026-03-17T12:00:00Z".into(),
            author: None,
            subject_state: Some("open".into()),
            draft: Some(false),
        }
    }

    fn new_poller_inner() -> PollerInner {
        PollerInner {
            known_ids: HashSet::new(),
            first_run: true,
            summary_buffer: Vec::new(),
            last_summary_flush: std::time::Instant::now(),
            task_handle: None,
            gh_last_modified: None,
            gh_last_results: Vec::new(),
            gh_detail_cache: HashMap::new(),
            gl_last_results: Vec::new(),
            gl_last_identity: None,
            backoff_until: None,
            last_emit_fingerprint: None,
        }
    }

    const GL_IDENTITY_A: &str = "alice@https://gitlab.com";
    const GL_IDENTITY_B: &str = "bob@https://gitlab.com";

    #[test]
    fn apply_gl_fetch_success_populates_cache() {
        let mut inner = new_poller_inner();
        let items = vec![make_gl_unified("gitlab-1")];

        let result = apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_A.into()),
            Some(GlFetch::Success(items.clone())),
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "gitlab-1");
        assert_eq!(inner.gl_last_results.len(), 1);
        assert_eq!(inner.gl_last_results[0].id, "gitlab-1");
    }

    #[test]
    fn apply_gl_fetch_failed_returns_cached_results() {
        // Simulates a failed fetch after a prior successful one. Every failure
        // kind (network error, non-2xx status, malformed JSON, unresolved
        // Keychain token) collapses to `GlFetch::Failed` before reaching this
        // function, so this covers all of them uniformly.
        let mut inner = new_poller_inner();
        inner.gl_last_results = vec![make_gl_unified("gitlab-1")];
        inner.gl_last_identity = Some(GL_IDENTITY_A.into());

        let result = apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_A.into()),
            Some(GlFetch::Failed),
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "gitlab-1");
        // Cache itself is left untouched, not just the returned value.
        assert_eq!(inner.gl_last_results.len(), 1);
        assert_eq!(inner.gl_last_results[0].id, "gitlab-1");
    }

    #[test]
    fn apply_gl_fetch_failed_with_empty_cache_returns_empty() {
        // Also covers an unresolved Keychain token: `do_poll` surfaces that
        // case as `Some(GlFetch::Failed)` too, so it takes the same path.
        let mut inner = new_poller_inner();

        let result = apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_A.into()),
            Some(GlFetch::Failed),
        );

        assert!(result.is_empty());
    }

    #[test]
    fn apply_gl_fetch_not_configured_clears_cache() {
        // `None` means GitLab isn't configured at all, which — unlike a
        // transient failure — should drop any previously cached results.
        let mut inner = new_poller_inner();
        inner.gl_last_results = vec![make_gl_unified("gitlab-1")];
        inner.gl_last_identity = Some(GL_IDENTITY_A.into());

        let result = apply_gl_fetch(&mut inner, None, None);

        assert!(result.is_empty());
        assert!(inner.gl_last_results.is_empty());
    }

    #[test]
    fn apply_gl_fetch_success_after_failure_replaces_cache() {
        let mut inner = new_poller_inner();
        inner.gl_last_results = vec![make_gl_unified("gitlab-1")];
        inner.gl_last_identity = Some(GL_IDENTITY_A.into());

        // A failed poll keeps the old cache...
        apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_A.into()),
            Some(GlFetch::Failed),
        );
        assert_eq!(inner.gl_last_results.len(), 1);

        // ...but a subsequent successful poll fully replaces it, including
        // dropping entries that are no longer present upstream.
        let result = apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_A.into()),
            Some(GlFetch::Success(vec![make_gl_unified("gitlab-2")])),
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "gitlab-2");
        assert_eq!(inner.gl_last_results.len(), 1);
        assert_eq!(inner.gl_last_results[0].id, "gitlab-2");
    }

    #[test]
    fn apply_gl_fetch_identity_change_drops_stale_cache_before_failure() {
        // Reconnecting with a different account/instance changes the
        // identity fingerprint. If the very next fetch under the new
        // identity fails, the previous identity's cached results must not
        // be resurfaced as if they belonged to the new one.
        let mut inner = new_poller_inner();
        inner.gl_last_results = vec![make_gl_unified("gitlab-1")];
        inner.gl_last_identity = Some(GL_IDENTITY_A.into());

        let result = apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_B.into()),
            Some(GlFetch::Failed),
        );

        assert!(result.is_empty());
        assert!(inner.gl_last_results.is_empty());
        assert_eq!(inner.gl_last_identity, Some(GL_IDENTITY_B.into()));
    }

    #[test]
    fn apply_gl_fetch_identity_change_then_success_populates_under_new_identity() {
        let mut inner = new_poller_inner();
        inner.gl_last_results = vec![make_gl_unified("gitlab-1")];
        inner.gl_last_identity = Some(GL_IDENTITY_A.into());

        let result = apply_gl_fetch(
            &mut inner,
            Some(GL_IDENTITY_B.into()),
            Some(GlFetch::Success(vec![make_gl_unified("gitlab-2")])),
        );

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "gitlab-2");
        assert_eq!(inner.gl_last_identity, Some(GL_IDENTITY_B.into()));
    }
}
