//! The set-up the integration tests share: the one `Config` literal, the app
//! over an in-memory database, and the request, seed and parse helpers several
//! files need. A helper only one file uses stays in that file.
//!
//! Nothing here can reach GitHub. Every base is passed in by the test, either
//! a wiremock server's or [`dead_base`].

// Every integration-test file is its own crate, so a helper it does not use
// would warn there.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, request};
use axum::response::Response;
use chrono_tz::Tz;
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use watchpost::config::{Config, TokenSource};
use watchpost::db::{Db, queries};
use watchpost::gh_client::GhClient;
use watchpost::routes::router;
use watchpost::state::AppState;
use watchpost::types::{AssetSnapshot, GhRepo, StatSnapshot};

/// A well-formed CSRF token: 64 lowercase hex chars, the shape the middleware
/// mints. Anything else is rejected as malformed and replaced.
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// ---------------------------------------------------------------------------
// Config and state
// ---------------------------------------------------------------------------

/// An address nothing listens on: a request to it fails the test rather than
/// silently succeeding.
pub fn dead_base() -> Url {
    "http://127.0.0.1:1/".parse().unwrap()
}

/// An install whose environment supplies the token `t`, with GitHub and its
/// package pages at `base`. A test that needs anything else says so with
/// struct-update syntax over this.
pub fn config(base: Url) -> Config {
    Config {
        github_token: Some("t".into()),
        cron_schedule: None,
        db_path: PathBuf::from(":memory:"),
        host: "127.0.0.1".into(),
        port: 8080,
        log_level: "info".into(),
        github_api_base: base.clone(),
        github_page_base: Some(base),
        timezone: Tz::UTC,
    }
}

/// State over an empty in-memory database. `token` is the resolved one: with
/// it comes a client for the config's API base, without it there is none.
pub fn state_with(cfg: Config, token: Option<&str>, source: TokenSource) -> Arc<AppState> {
    let gh = token.map(|t| GhClient::new(t, cfg.github_api_base.clone()).unwrap());
    Arc::new(AppState::new(
        Db::open_in_memory().unwrap(),
        cfg,
        gh,
        token,
        source,
    ))
}

/// The state of [`config`]'s install.
pub fn state(base: Url) -> Arc<AppState> {
    state_with(config(base), Some("t"), TokenSource::Env)
}

/// The state of an install nobody has given a token to yet.
pub fn state_without_a_token(base: Url) -> Arc<AppState> {
    let cfg = Config {
        github_token: None,
        ..config(base)
    };
    state_with(cfg, None, TokenSource::Unset)
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// The real router and the state behind it. A test file adds the helpers only
/// it needs in an `impl Harness` of its own.
pub struct Harness {
    pub app: Router,
    pub state: Arc<AppState>,
}

/// A configured install whose GitHub client points at [`dead_base`]: rendering
/// a page or editing local data must never spend a request.
pub fn harness() -> Harness {
    Harness::over(state(dead_base()))
}

impl Harness {
    pub fn over(state: Arc<AppState>) -> Self {
        Self {
            app: router(Arc::clone(&state)),
            state,
        }
    }

    pub async fn get(&self, uri: &str) -> Response {
        get_from(&self.app, uri).await
    }

    pub async fn seed_stars(&self, id: i64, date: String, stars: i64) {
        let snapshot = StatSnapshot {
            stars: Some(stars),
            ..StatSnapshot::default()
        };
        self.state
            .db
            .call(move |c| queries::upsert_stats(c, id, &date, &snapshot))
            .await
            .unwrap();
    }

    pub async fn seed_asset(&self, id: i64, date: String, tag: &str, name: &str, count: i64) {
        self.seed_uploaded_asset(id, date, tag, name, count, None)
            .await;
    }

    pub async fn seed_uploaded_asset(
        &self,
        id: i64,
        date: String,
        tag: &str,
        name: &str,
        count: i64,
        created_at: Option<String>,
    ) {
        let snapshot = AssetSnapshot {
            release_tag: tag.to_owned(),
            asset_name: name.to_owned(),
            download_count: count,
            created_at,
        };
        self.state
            .db
            .call(move |c| queries::upsert_release_assets(c, id, &date, &[snapshot]))
            .await
            .unwrap();
    }

    pub async fn seed_pulls(&self, id: i64, date: String, pulls: i64) {
        self.state
            .db
            .call(move |c| queries::upsert_container_pulls(c, id, &date, pulls))
            .await
            .unwrap();
    }

    pub async fn hide(&self, id: i64) {
        self.state
            .db
            .call(move |c| queries::mark_hidden(c, &[id]))
            .await
            .unwrap();
    }
}

/// The router of a fresh [`harness`], for a test that never looks at the state.
pub fn app() -> Router {
    harness().app
}

// ---------------------------------------------------------------------------
// Requests and responses
// ---------------------------------------------------------------------------

pub async fn get_from(app: &Router, uri: &str) -> Response {
    app.clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// `GET uri` from a fresh [`app`].
pub async fn get(uri: &str) -> Response {
    get_from(&app(), uri).await
}

/// Both halves of the double-submit pair: the cookie and the matching header.
pub fn with_csrf(req: request::Builder, token: &str) -> request::Builder {
    req.header("cookie", format!("wp_csrf_http={token}"))
        .header("x-csrf-token", token)
}

/// The CSRF token a cookie-less page load was given, i.e. what a browser would
/// send back.
pub fn minted_token(resp: &Response) -> String {
    header(resp, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .trim()
        .strip_prefix("wp_csrf_http=")
        .expect("first visit must set wp_csrf_http")
        .to_owned()
}

pub fn header(resp: &Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .unwrap_or_else(|| panic!("missing {name} header"))
        .to_str()
        .unwrap()
        .to_owned()
}

pub async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The JSON island `id` embedded in a page, parsed.
pub fn island(body: &str, id: &str) -> Value {
    let open = format!(r#"<script type="application/json" id="{id}">"#);
    let rest = body
        .split(&open)
        .nth(1)
        .unwrap_or_else(|| panic!("no {id} island in {body}"));
    let json = rest.split("</script>").next().expect("island must close");
    serde_json::from_str(json).unwrap_or_else(|e| panic!("bad {id} json {json:?}: {e}"))
}

/// The day labels of a chart payload.
pub fn labels(payload: &Value) -> Vec<String> {
    serde_json::from_value(payload["labels"].clone()).expect("labels missing/ill-shaped")
}

/// The last `n` values of a series. The payload always spans the whole history
/// (the client zooms by slicing it), so a test about a handful of recent days
/// asserts on its tail rather than on the whole array.
pub fn tail(values: &[Option<i64>], n: usize) -> Vec<Option<i64>> {
    values[values.len() - n..].to_vec()
}

/// Position of `needle` in `haystack`, for asserting relative row order.
pub fn at(haystack: &str, needle: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not found in {haystack}"))
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// The UTC day key `n` days back.
pub fn days_ago(n: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(n))
        .format("%Y-%m-%d")
        .to_string()
}

pub fn today() -> String {
    days_ago(0)
}

/// A repo as GitHub's API describes it.
pub fn repo_json(id: i64, name: &str) -> Value {
    json!({
        "id": id,
        "full_name": name,
        "description": "desc",
        "homepage": null,
        "archived": false,
        "fork": false,
        "stargazers_count": 10,
        "forks_count": 4,
        "subscribers_count": 3,
        "open_issues_count": 5,
    })
}

pub fn gh_repo(id: i64, name: &str) -> GhRepo {
    serde_json::from_value(repo_json(id, name)).unwrap()
}

/// Store `repo` the way discovery does, then track it or not.
pub async fn store_repo(db: &Db, repo: GhRepo, tracked: bool) {
    db.call(move |c| {
        queries::upsert_repo(c, &repo)?;
        queries::set_tracked(c, repo.id, tracked)
    })
    .await
    .unwrap();
}

/// `GET p` answering 200 with `body`.
pub async fn mount_json(server: &MockServer, p: String, body: Value) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// `/rate_limit` answering `status`: the endpoint a token check probes.
pub async fn mount_rate_limit(server: &MockServer, status: u16, body: Value) {
    Mock::given(method("GET"))
        .and(path("/rate_limit"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// A server that answers `/rate_limit` and nothing else.
pub async fn mock_rate_limit(status: u16, body: Value) -> MockServer {
    let server = MockServer::start().await;
    mount_rate_limit(&server, status, body).await;
    server
}
