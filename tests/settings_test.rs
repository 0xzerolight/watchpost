//! Router-level proofs for the settings page: the repo picker (list, discover,
//! save) and the guarded sync-now control.
//!
//! Two properties carry the weight here. A discovery failure must degrade to a
//! notice inside the fragment rather than a 500 that leaves the page blank, and
//! a second "Sync now" click while a cycle is in flight must not start a second
//! cycle — proven by counting the requests wiremock actually received.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use chrono_tz::Tz;
use watchpost::config::{Config, TokenSource};
use watchpost::db::{Db, queries};
use watchpost::gh_client::GhClient;
use watchpost::routes::router;
use watchpost::state::{AppState, CycleAbort, SyncStatus};
use watchpost::types::GhRepo;

const REPO_A: &str = "octo/aaa";
const REPO_B: &str = "octo/bbb";
const ID_A: i64 = 1;
const ID_B: i64 = 2;
/// A well-formed CSRF token: 64 lowercase hex chars. The POSTs below are
/// rejected for the missing header, not for a malformed cookie.
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    app: Router,
    server: MockServer,
    state: Arc<AppState>,
}

async fn harness() -> Harness {
    harness_with_token("t", TokenSource::Env).await
}

/// The same harness with the token said to have come from `source`. The token
/// text is distinguishable so a leak is unambiguous.
async fn harness_with_token(token: &str, source: TokenSource) -> Harness {
    let server = MockServer::start().await;
    let base: Url = server.uri().parse().unwrap();
    let cfg = Config {
        github_token: match source {
            TokenSource::Env => Some(token.to_owned()),
            _ => None,
        },
        cron_schedule: None,
        db_path: PathBuf::from(":memory:"),
        host: "127.0.0.1".into(),
        port: 8080,
        log_level: "info".into(),
        github_api_base: base.clone(),
        github_page_base: Some(base.clone()),
        timezone: Tz::UTC,
    };
    let state = Arc::new(AppState::new(
        Db::open_in_memory().unwrap(),
        cfg,
        Some(GhClient::new(token, base).unwrap()),
        Some(token),
        source,
    ));
    Harness {
        app: router(Arc::clone(&state)),
        server,
        state,
    }
}

impl Harness {
    async fn get(&self, uri: &str) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// GET as htmx would, targeting `target_id` (htmx sends the bare id).
    async fn get_hx(&self, uri: &str, target_id: &str) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("hx-request", "true")
                    .header("hx-target", target_id)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// A form POST carrying a valid double-submit token pair.
    async fn post_form(&self, uri: &str, body: &str, token: &str) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(
                Request::post(uri)
                    .header("cookie", format!("wp_csrf_http={token}"))
                    .header("x-csrf-token", token)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// The token the first page render embeds, i.e. what a browser would send.
    async fn csrf_token(&self) -> String {
        let resp = self.get("/settings").await;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.headers()
            .get("set-cookie")
            .expect("first visit must set wp_csrf_http")
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .trim()
            .strip_prefix("wp_csrf_http=")
            .unwrap()
            .to_owned()
    }

    async fn seed(&self, id: i64, name: &str, tracked: bool) {
        let repo = gh_repo(id, name);
        self.state
            .db
            .call(move |c| {
                queries::upsert_repo(c, &repo)?;
                queries::set_tracked(c, id, tracked)
            })
            .await
            .unwrap();
    }

    async fn tracked_ids(&self) -> HashSet<i64> {
        self.state
            .db
            .call(|c| queries::tracked_repos(c))
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    }

    async fn known_names(&self) -> Vec<String> {
        self.state
            .db
            .call(|c| queries::known_repos(c))
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect()
    }

    /// Requests wiremock saw for exactly this path.
    async fn hits(&self, p: &str) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == p)
            .count()
    }

    /// Block until the spawned cycle reports `Done`, or fail the test.
    async fn wait_for_done(&self) -> (u32, Vec<(String, String)>) {
        for _ in 0..400 {
            let done = match &*self.state.sync.lock().unwrap() {
                SyncStatus::Done { ok, failed, .. } => Some((*ok, failed.clone())),
                _ => None,
            };
            if let Some(done) = done {
                return done;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("cycle never reached Done");
    }
}

fn repo_json(id: i64, name: &str) -> Value {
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

fn gh_repo(id: i64, name: &str) -> GhRepo {
    serde_json::from_value(repo_json(id, name)).unwrap()
}

async fn mount_json(server: &MockServer, p: String, body: Value) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// `/rate_limit` answering `status` — the endpoint a token check probes.
async fn mount_rate_limit(server: &MockServer, status: u16, body: Value) {
    Mock::given(method("GET"))
        .and(path("/rate_limit"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// Every per-repo endpoint one cycle touches, answering 200.
async fn mount_full_repo(server: &MockServer, id: i64, name: &str) {
    mount_json(server, format!("/repos/{name}"), repo_json(id, name)).await;
    mount_json(server, format!("/repos/{name}/pulls"), json!([])).await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/views"),
        json!({"count": 0, "uniques": 0, "views": []}),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/clones"),
        json!({"count": 0, "uniques": 0, "clones": []}),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/popular/referrers"),
        json!([]),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/popular/paths"),
        json!([]),
    )
    .await;
    mount_json(server, format!("/repos/{name}/releases"), json!([])).await;
    mount_json(server, format!("/repos/{name}/stargazers"), json!([])).await;
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

// ---------------------------------------------------------------------------
// GET /settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_page_lists_known_repos() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    h.seed(ID_B, REPO_B, false).await;

    let resp = h.get("/settings").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.starts_with("<!DOCTYPE html>"), "body was {body}");
    // The page states what it is, in the shared header block, and stops there.
    assert!(
        body.contains(
            r#"<header class="wp-page-header"><hgroup><h1>Settings</h1></hgroup></header>"#
        ),
        "body was {body}"
    );
    assert!(body.contains(REPO_A), "body was {body}");
    assert!(body.contains(REPO_B), "body was {body}");
    // The tracked repo's box is checked, the untracked one's is not.
    assert!(
        body.contains(r#"name="tracked" value="1" checked"#),
        "body was {body}"
    );
    assert!(
        body.contains(r#"name="tracked" value="2""#) && !body.contains(r#"value="2" checked"#),
        "body was {body}"
    );
    // The picker's section is the anchor the empty states and the setup
    // redirect point at.
    assert!(
        body.contains(r#"<section id="wp-repos"><h2>Repositories</h2><form id="repos-picker""#),
        "body was {body}"
    );

    // Viewing settings must never reach GitHub.
    assert_eq!(h.server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn settings_page_returns_only_the_fragment_for_an_htmx_target() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;

    let body = body_string(h.get_hx("/settings", "repos-picker").await).await;
    assert!(!body.contains("<!DOCTYPE html>"), "body was {body}");
    assert!(body.starts_with(r#"<form id="repos-picker""#), "{body}");
    assert!(body.contains(REPO_A), "body was {body}");
}

#[tokio::test]
async fn picker_form_carries_the_save_request() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;

    let body = body_string(h.get("/settings").await).await;

    // Enter in a field submits the form, so the save has to be the *form's*
    // request. With it on the Save button, the keypress reached nothing.
    assert!(
        body.contains(r#"<form id="repos-picker" hx-post="/settings/repos""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<button type="submit" id="repos-save">"#),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// POST /settings/discover
// ---------------------------------------------------------------------------

#[tokio::test]
async fn discover_upserts_from_github() {
    let h = harness().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)])),
        )
        .mount(&h.server)
        .await;
    let token = h.csrf_token().await;

    let resp = h.post_form("/settings/discover", "", &token).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.starts_with(r#"<form id="repos-picker""#), "{body}");
    assert!(
        body.contains("2 repositories loaded from GitHub · selections kept."),
        "{body}"
    );
    assert!(body.contains(REPO_A) && body.contains(REPO_B), "{body}");
    assert_eq!(h.known_names().await, vec![REPO_A, REPO_B]);
    // Discovery must not silently start tracking anything.
    assert!(h.tracked_ids().await.is_empty());
}

#[tokio::test]
async fn one_discovered_repository_is_singular() {
    let h = harness().await;
    mount_json(
        &h.server,
        "/user/repos".into(),
        json!([repo_json(ID_A, REPO_A)]),
    )
    .await;
    let token = h.csrf_token().await;

    let body = body_string(h.post_form("/settings/discover", "", &token).await).await;
    assert!(
        body.contains("1 repository loaded from GitHub · selections kept."),
        "{body}"
    );
}

#[tokio::test]
async fn discover_error_shows_notice_not_500() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&h.server)
        .await;
    let token = h.csrf_token().await;

    let resp = h
        .post_form(
            "/settings/discover",
            &format!("known={ID_A}&tracked={ID_A}"),
            &token,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(
        body.contains("Could not load repositories from GitHub: "),
        "{body}"
    );
    // The known list still renders, so the picker is not wiped by a failure.
    assert!(body.contains(REPO_A), "body was {body}");
}

/// Discovery mutates the db and spends a GitHub request, so it has to be a
/// POST that the CSRF middleware actually guards. Without the header the
/// request must die in middleware — before any GitHub call.
#[tokio::test]
async fn discover_without_csrf_is_403_and_never_calls_github() {
    let h = harness().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([repo_json(ID_A, REPO_A)])))
        .mount(&h.server)
        .await;

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::post("/settings/discover")
                .header("cookie", format!("wp_csrf_http={TOKEN}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(""))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(h.hits("/user/repos").await, 0);
    assert!(h.known_names().await.is_empty());
}

/// A closed rate gate means every request would fail anyway; the button must
/// say so instead of burning the one call that proves it.
#[tokio::test]
async fn discover_with_a_closed_gate_does_not_call_github() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([repo_json(ID_B, REPO_B)])))
        .mount(&h.server)
        .await;
    h.state
        .gate
        .block_until(chrono::Utc::now() + chrono::Duration::hours(1));
    let token = h.csrf_token().await;

    let resp = h
        .post_form(
            "/settings/discover",
            &format!("known={ID_A}&tracked={ID_A}"),
            &token,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(
        body.contains("GitHub rate limit reached, so watchpost is not contacting GitHub."),
        "body was {body}"
    );
    // The deadline is a `<time>` counted down in the display zone, not a raw
    // UTC instant with milliseconds.
    assert!(
        body.contains("It resets <time datetime=\""),
        "body was {body}"
    );
    assert!(body.contains("in 59m"), "body was {body}");
    assert!(!body.contains("Rate limited until"), "body was {body}");
    // The picker still renders what is known, and nothing was requested.
    assert!(body.contains(REPO_A), "body was {body}");
    assert_eq!(h.hits("/user/repos").await, 0);
}

/// A refresh re-renders the form, so it must mirror the boxes as submitted —
/// otherwise ticking three repos and hitting Refresh silently discards them.
/// It must equally not *save* them: only Save writes.
#[tokio::test]
async fn discover_keeps_unsaved_selections_without_saving_them() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, false).await;
    h.seed(ID_B, REPO_B, true).await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)])),
        )
        .mount(&h.server)
        .await;
    let token = h.csrf_token().await;

    // The form as the browser has it: A newly ticked, B newly unticked.
    let body = body_string(
        h.post_form(
            "/settings/discover",
            &format!("known={ID_A}&known={ID_B}&tracked={ID_A}"),
            &token,
        )
        .await,
    )
    .await;

    assert!(
        body.contains(r#"name="tracked" value="1" checked"#),
        "the unsaved tick must survive the refresh; body was {body}"
    );
    assert!(
        !body.contains(r#"value="2" checked"#),
        "the unsaved untick must survive the refresh; body was {body}"
    );
    assert!(body.contains("selections kept"), "body was {body}");
    // Rendered checked, the ticks look saved to the browser; this is what stops
    // the end of a sync from replacing them.
    assert!(
        body.starts_with(r#"<form id="repos-picker" data-unsaved "#),
        "body was {body}"
    );
    // Refresh is not Save: the db still holds the saved state.
    assert_eq!(h.tracked_ids().await, HashSet::from([ID_B]));
}

/// A tracked repo can be hidden when the page renders (the token lost sight of
/// it) and back by the time Refresh asks. The page never offered a box for it,
/// so its absence from the form is not an untick.
#[tokio::test]
async fn a_tracked_repo_that_comes_back_during_a_refresh_stays_ticked() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    h.seed(ID_B, REPO_B, true).await;
    h.state
        .db
        .call(|c| queries::mark_hidden(c, &[ID_B]))
        .await
        .unwrap();
    mount_json(
        &h.server,
        "/user/repos".into(),
        json!([repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)]),
    )
    .await;
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form(
            "/settings/discover",
            &format!("known={ID_A}&tracked={ID_A}"),
            &token,
        )
        .await,
    )
    .await;

    assert!(
        body.contains(r#"name="tracked" value="2" checked"#),
        "{body}"
    );
    // The next save has to know the row was shown this time.
    assert!(
        body.contains(r#"<input type="hidden" name="known" value="2">"#),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// POST /settings/repos
// ---------------------------------------------------------------------------

#[tokio::test]
async fn save_toggles_tracked() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    h.seed(ID_B, REPO_B, false).await;
    let token = h.csrf_token().await;

    // Only B is checked: A must be untracked and B tracked.
    let resp = h
        .post_form(
            "/settings/repos",
            &format!("known={ID_A}&known={ID_B}&tracked={ID_B}"),
            &token,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.starts_with(r#"<form id="repos-picker""#), "{body}");
    assert!(body.contains("Saved"), "body was {body}");
    assert!(!body.contains("data-unsaved"), "body was {body}");
    assert_eq!(h.tracked_ids().await, HashSet::from([ID_B]));
    assert!(
        body.contains(r#"name="tracked" value="2" checked"#),
        "re-rendered fragment must show the new state; body was {body}"
    );
}

#[tokio::test]
async fn save_with_no_boxes_checked_untracks_everything() {
    // A form with every checkbox cleared posts no `tracked` key at all — the
    // handler must read that as "track nothing", not as "no change".
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    h.seed(ID_B, REPO_B, true).await;
    let token = h.csrf_token().await;

    let resp = h
        .post_form(
            "/settings/repos",
            &format!("known={ID_A}&known={ID_B}"),
            &token,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(h.tracked_ids().await.is_empty());
}

/// A page rendered before a background cycle un-hid a repo posts a form that
/// never mentions it. That silently stopped collecting it.
#[tokio::test]
async fn save_leaves_a_repo_the_page_did_not_show_alone() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    h.seed(ID_B, REPO_B, true).await;
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form("/settings/repos", &format!("known={ID_A}"), &token)
            .await,
    )
    .await;

    assert_eq!(h.tracked_ids().await, HashSet::from([ID_B]));
    assert!(body.contains("Saved — tracking 1 repository."), "{body}");
}

/// A bare "Saved" said nothing about what was saved, or that a newly tracked
/// repo stays empty until a cycle collects it.
#[tokio::test]
async fn saving_says_what_is_tracked_and_when_new_ones_fill_in() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, false).await;
    h.seed(ID_B, REPO_B, false).await;
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form(
            "/settings/repos",
            &format!("known={ID_A}&known={ID_B}&tracked={ID_A}"),
            &token,
        )
        .await,
    )
    .await;
    assert!(body.contains("Saved — tracking 1 repository."), "{body}");
    // The confirmation lands in the picker's own swap, so it goes to the
    // shell's live region (`#wp-live`) through `data-announce` rather than a
    // role of its own.
    assert!(
        body.contains(r#"<p class="wp-notice wp-notice-success" data-announce>Saved"#),
        "{body}"
    );
    assert!(!body.contains(r#"role="status""#), "{body}");
    // The harness runs no scheduler, so the next sync reads as not scheduled.
    assert!(
        body.contains(
            "New ones fill in on the next sync (not scheduled), or press Sync now above."
        ),
        "{body}"
    );

    let again = body_string(
        h.post_form(
            "/settings/repos",
            &format!("known={ID_A}&known={ID_B}&tracked={ID_A}"),
            &token,
        )
        .await,
    )
    .await;
    assert!(again.contains("Saved — no changes."), "{again}");
    assert!(!again.contains("New ones"), "{again}");
}

#[tokio::test]
async fn an_unticked_repo_moves_into_the_not_tracked_group_on_save() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    h.seed(ID_B, REPO_B, true).await;
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form(
            "/settings/repos",
            &format!("known={ID_A}&known={ID_B}&tracked={ID_B}"),
            &token,
        )
        .await,
    )
    .await;

    let at = |needle: &str| {
        body.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing from {body}"))
    };
    let b = at(r#"<label for="track-2">"#);
    let group = at("<summary>Not tracked (1)</summary>");
    let a = at(r#"<label for="track-1">"#);
    assert!(b < group && group < a, "{body}");
    assert!(body.contains("Saved — tracking 1 repository."), "{body}");
    assert!(!body.contains("New ones"), "{body}");
}

/// The picker's markup names these classes and the stylesheet is what makes
/// the table fit a phone; renaming one side alone fails nothing else.
#[tokio::test]
async fn the_picker_styles_ship_in_the_stylesheet() {
    let h = harness().await;
    let css = body_string(h.get("/assets/app.css").await).await;
    for needle in [".wp-picker :is(th, td)", ".wp-picker-more", ".wp-tag {"] {
        assert!(css.contains(needle), "{needle} missing from app.css");
    }
}

#[tokio::test]
async fn csrf_enforced_on_settings_posts() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;

    for uri in ["/settings/repos", "/settings/schedule", "/sync"] {
        let resp = h
            .app
            .clone()
            .oneshot(
                Request::post(uri)
                    .header("cookie", format!("wp_csrf_http={TOKEN}"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("tracked=1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    // The rejected save changed nothing.
    assert_eq!(h.tracked_ids().await, HashSet::from([ID_A]));
}

// ---------------------------------------------------------------------------
// POST /sync, GET /sync/status
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sync_start_twice_single_run() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    // Discovery is deliberately slow so the second POST provably lands while
    // the first cycle is still in flight — without the delay the cycle could
    // legitimately finish in between and a second run would be correct.
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([repo_json(ID_A, REPO_A)]))
                .set_delay(Duration::from_millis(300)),
        )
        .mount(&h.server)
        .await;
    mount_full_repo(&h.server, ID_A, REPO_A).await;
    let token = h.csrf_token().await;

    let first = body_string(h.post_form("/sync", "", &token).await).await;
    let second = body_string(h.post_form("/sync", "", &token).await).await;

    for body in [&first, &second] {
        assert!(body.contains(r#"id="sync-status""#), "body was {body}");
        assert!(body.contains(r#"hx-trigger="every 2s""#), "body was {body}");
        assert!(body.contains("Syncing"), "body was {body}");
    }

    let (ok, failed) = h.wait_for_done().await;
    assert_eq!((ok, failed.len()), (1, 0));
    // One cycle ran, not two: the second click never reached the collector.
    assert_eq!(h.hits("/user/repos").await, 1);
    assert_eq!(h.hits(&format!("/repos/{REPO_A}")).await, 1);
}

/// A claim whose cycle never runs must not wedge the UI on "Syncing".
///
/// Holding `sync_guard` for the whole test reproduces the real race exactly
/// and makes it deterministic: the handler claims `Running`, and the spawned
/// `try_run_cycle` can only fail its `try_lock` and return `None` without ever
/// touching the status. The poll loop then just waits for that task to be
/// scheduled — no cycle can run to muddy the result, so a status stuck on
/// `Running` means the claim was genuinely dropped.
#[tokio::test]
async fn sync_claim_is_released_when_no_cycle_runs() {
    let h = harness().await;
    let _guard = Arc::clone(&h.state.sync_guard).lock_owned().await;
    // A previous cycle already finished into Done — the exact window in which
    // finish() has run but the guard is not yet dropped.
    *h.state.sync.lock().unwrap() = SyncStatus::Done {
        finished: chrono::Utc::now(),
        ok: 1,
        failed: vec![],
        skipped: 0,
        tracked: 1,
        aborted: None,
    };
    let token = h.csrf_token().await;

    let body = body_string(h.post_form("/sync", "", &token).await).await;
    assert!(body.contains("Syncing"), "body was {body}");
    assert!(
        matches!(*h.state.sync.lock().unwrap(), SyncStatus::Running { .. }),
        "the POST must claim Running"
    );

    for _ in 0..400 {
        if !matches!(*h.state.sync.lock().unwrap(), SyncStatus::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(
        matches!(*h.state.sync.lock().unwrap(), SyncStatus::Idle),
        "a dropped claim must reset to Idle, not stay stuck Running"
    );
    // Nothing was collected, so the status is honest: no cycle ever started.
    assert_eq!(h.hits("/user/repos").await, 0);
}

/// The compare-and-clear must never clobber a status a real cycle wrote.
#[tokio::test]
async fn sync_claim_release_does_not_clobber_a_later_cycle() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;
    mount_json(&h.server, "/user/repos".into(), json!([])).await;
    mount_full_repo(&h.server, ID_A, REPO_A).await;
    let token = h.csrf_token().await;

    h.post_form("/sync", "", &token).await;
    let (ok, failed) = h.wait_for_done().await;
    assert_eq!((ok, failed.len()), (1, 0));

    // Give the spawned task's tail every chance to overwrite Done with Idle.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        matches!(*h.state.sync.lock().unwrap(), SyncStatus::Done { .. }),
        "a completed cycle keeps its Done status"
    );
}

#[tokio::test]
async fn sync_status_is_idle_before_any_cycle() {
    let h = harness().await;
    let body = body_string(h.get("/sync/status").await).await;

    assert!(body.contains("No sync since watchpost started."), "{body}");
    assert!(body.contains("wp-notice-info"), "{body}");
    assert!(!body.contains("hx-trigger"), "body was {body}");
}

/// The picker is only as fresh as the page. The poll that finds the cycle over
/// is what tells app.js to fetch it again; one that fired during the cycle
/// would refetch it every two seconds.
#[tokio::test]
async fn only_the_poll_that_finds_the_sync_finished_asks_for_a_fresh_picker() {
    let h = harness().await;
    *h.state.sync.lock().unwrap() = SyncStatus::Running {
        started: chrono::Utc::now(),
    };
    let running = h.get("/sync/status").await;
    assert!(running.headers().get("hx-trigger").is_none());

    // A cycle that stopped early has changed rows too.
    for aborted in [None, Some(CycleAbort::TokenRejected)] {
        *h.state.sync.lock().unwrap() = SyncStatus::Done {
            finished: chrono::Utc::now(),
            ok: 0,
            failed: Vec::new(),
            skipped: 0,
            tracked: 0,
            aborted,
        };
        let done = h.get("/sync/status").await;
        assert_eq!(done.headers()["hx-trigger"], "wp-synced", "{aborted:?}");
    }

    // What app.js then asks for is the picker alone.
    h.seed(ID_A, REPO_A, false).await;
    let picker = body_string(h.get_hx("/settings", "repos-picker").await).await;
    assert!(picker.starts_with(r#"<form id="repos-picker""#), "{picker}");
    assert!(picker.contains(REPO_A), "{picker}");
}

/// The setup page sends the reader here while the first discovery is still
/// running. The page used to ask them to load what was already loading.
#[tokio::test]
async fn a_first_run_says_the_repositories_are_loading() {
    let h = harness().await;
    *h.state.sync.lock().unwrap() = SyncStatus::Running {
        started: chrono::Utc::now(),
    };
    let body = body_string(h.get("/settings").await).await;
    assert!(
        body.contains(r#"<div id="repos-picker"><p aria-busy="true">Loading your repositories…"#),
        "{body}"
    );
    assert!(!body.contains("No repositories known yet"), "{body}");
    assert!(!body.contains("pick repositories below"), "{body}");

    h.seed(ID_A, REPO_A, false).await;
    let known = body_string(h.get("/settings").await).await;
    assert!(!known.contains("Loading your repositories"), "{known}");
    assert!(known.contains(REPO_A), "{known}");
}

#[tokio::test]
async fn done_fragment_has_no_polling_trigger() {
    let h = harness().await;
    *h.state.sync.lock().unwrap() = SyncStatus::Done {
        finished: chrono::Utc::now(),
        ok: 3,
        failed: vec![(REPO_B.to_owned(), "github 502".to_owned())],
        skipped: 0,
        tracked: 4,
        aborted: None,
    };

    let resp = h.get("/sync/status").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.contains("Synced 3 repositories · "), "body was {body}");
    // The exact instant survives the move to `<time>`: it is the title, not
    // the visible text.
    assert!(body.contains(r#"<time datetime=""#), "body was {body}");
    assert!(body.contains(" UTC\""), "body was {body}");
    assert!(
        body.contains(REPO_B) && body.contains("github 502"),
        "{body}"
    );
    // Polling stops by construction once a cycle is done.
    assert!(!body.contains("hx-trigger"), "body was {body}");
    // The control to start another cycle survives the swap.
    assert!(body.contains(r#"hx-post="/sync""#), "body was {body}");
}

/// A cycle with nothing tracked used to finish as a green "Synced 0 repos":
/// a success on the one screen where the reader still has to pick something.
#[tokio::test]
async fn a_cycle_with_nothing_tracked_asks_for_a_pick_rather_than_reporting_success() {
    let h = harness().await;
    let token = h.csrf_token().await;

    h.post_form("/sync", "", &token).await;
    let (ok, failed) = h.wait_for_done().await;
    assert_eq!((ok, failed.len()), (0, 0));

    let body = body_string(h.get("/sync/status").await).await;
    assert!(
        body.contains("Nothing to sync yet — pick repositories below."),
        "{body}"
    );
    assert!(body.contains("wp-notice-info"), "{body}");
    assert!(!body.contains("wp-notice-success"), "{body}");
}

/// `#sync-status` is replaced on every poll, and a live region only announces
/// changes to a node that was already there. So the panel marks its sentence
/// for the shell's one region (`#wp-live`, outside every swap target) and
/// never carries a region of its own.
#[tokio::test]
async fn the_sync_sentence_is_spoken_by_the_shell_region_not_the_panel() {
    let h = harness().await;

    let page = body_string(h.get("/settings").await).await;
    assert_eq!(page.matches(r#"id="wp-live""#).count(), 1, "{page}");
    assert!(
        page.find(r#"<div id="sync-status""#).unwrap() < page.find(r#"id="wp-live""#).unwrap(),
        "the region must sit outside the panel, after main: {page}"
    );

    let fragment = body_string(h.get("/sync/status").await).await;
    assert!(!fragment.contains("wp-live"), "{fragment}");
    assert_eq!(fragment.matches("data-announce").count(), 1, "{fragment}");
    assert!(!fragment.contains(r#"role="status""#), "{fragment}");
}

// ---------------------------------------------------------------------------
// The GitHub token panel
// ---------------------------------------------------------------------------

/// An environment token cannot be replaced from a browser — the next boot
/// would read the environment again and overwrite whatever was saved — so the
/// panel states where it came from instead of offering a field.
#[tokio::test]
async fn the_settings_page_says_when_the_token_came_from_the_environment() {
    let h = harness_with_token("ghp_env_5678", TokenSource::Env).await;

    let body = body_string(h.get("/settings").await).await;

    assert!(body.contains("WATCHPOST_GITHUB_TOKEN"), "{body}");
    assert!(body.contains("…5678"), "{body}");
    assert!(
        !body.contains(r#"hx-post="/settings/token""#),
        "an env token must not offer a form:\n{body}"
    );
}

#[tokio::test]
async fn a_stored_token_is_offered_for_replacement() {
    let h = harness_with_token("ghp_db_4321", TokenSource::Database).await;

    let body = body_string(h.get("/settings").await).await;

    assert!(body.contains(r#"hx-post="/settings/token""#), "{body}");
    assert!(body.contains("…4321"), "{body}");
}

#[tokio::test]
async fn the_token_is_never_rendered_in_full() {
    let h = harness_with_token("ghp_SECRETSECRET1234", TokenSource::Database).await;

    let body = body_string(h.get("/settings").await).await;

    assert!(!body.contains("ghp_SECRETSECRET1234"), "the token leaked");
    assert!(!body.contains("SECRETSECRET"), "the token leaked");
    assert!(body.contains("…1234"), "{body}");
}

#[tokio::test]
async fn a_stored_token_can_be_replaced_from_the_settings_page() {
    let h = harness_with_token("ghp_db_4321", TokenSource::Database).await;
    mount_rate_limit(
        &h.server,
        200,
        json!({
            "resources": { "core": { "limit": 5000, "remaining": 4999, "used": 1, "reset": 0 } }
        }),
    )
    .await;
    let csrf = h.csrf_token().await;

    let resp = h
        .post_form("/settings/token", "token=ghp_rotated9999", &csrf)
        .await;

    assert_eq!(resp.status(), StatusCode::OK);
    let stored = h
        .state
        .db
        .call(|c| queries::get_setting(c, queries::GITHUB_TOKEN_KEY))
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("ghp_rotated9999"));
    assert_eq!(h.state.gh_slot().hint.as_deref(), Some("9999"));

    let body = body_string(resp).await;
    assert!(body.contains("Token saved"), "{body}");
    assert!(body.contains("…9999"), "{body}");
}

/// A rejected replacement must leave the working token in place: rotating is
/// not a reason to lose the credential the install is already collecting with.
#[tokio::test]
async fn a_rejected_replacement_keeps_the_current_token() {
    let h = harness_with_token("ghp_db_4321", TokenSource::Database).await;
    mount_rate_limit(&h.server, 401, json!({"message": "Bad credentials"})).await;
    let csrf = h.csrf_token().await;

    let resp = h.post_form("/settings/token", "token=ghp_bad", &csrf).await;

    let slot = h.state.gh_slot();
    assert_eq!(slot.hint.as_deref(), Some("4321"));
    assert!(slot.client.is_some());
    let body = body_string(resp).await;
    assert!(body.contains("GitHub rejected that token"), "{body}");
    // The field says so itself, as the setup page's does.
    assert!(body.contains(r#"aria-invalid="true""#), "{body}");
    assert!(
        body.contains(r#"aria-describedby="settings-token-error""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<div id="settings-token-error">"#),
        "{body}"
    );
    assert!(!body.contains("ghp_bad"), "{body}");
}

/// A repo that failed under the old token can be a day into its backoff. The
/// new one is the likely cure, so the next sync has to try the repo.
#[tokio::test]
async fn a_new_token_takes_repos_out_of_backoff() {
    let h = harness_with_token("ghp_db_4321", TokenSource::Database).await;
    mount_rate_limit(
        &h.server,
        200,
        json!({
            "resources": { "core": { "limit": 5000, "remaining": 4999, "used": 1, "reset": 0 } }
        }),
    )
    .await;
    h.seed(ID_A, REPO_A, true).await;
    let until = (chrono::Utc::now() + chrono::Duration::hours(20)).to_rfc3339();
    h.state
        .db
        .call(move |c| queries::record_sync_err(c, ID_A, "refused", Some(&until)))
        .await
        .unwrap();
    let csrf = h.csrf_token().await;

    h.post_form("/settings/token", "token=ghp_rotated9999", &csrf)
        .await;

    let row = h
        .state
        .db
        .call(|c| queries::tracked_repos(c))
        .await
        .unwrap()
        .remove(0);
    assert_eq!((row.error_streak, row.backoff_until), (0, None));
    // Still the last thing known about the repo, until a sync says otherwise.
    assert_eq!(row.last_error.as_deref(), Some("refused"));
    let report = watchpost::collector::run_cycle(Arc::clone(&h.state)).await;
    assert_eq!((report.repos_tracked, report.repos_skipped), (1, 0));
}

/// The panel offers no form when the environment owns the token, and the
/// endpoint behind the form has to hold to the same rule.
#[tokio::test]
async fn an_environment_token_cannot_be_replaced_from_the_settings_page() {
    let h = harness_with_token("ghp_env_5678", TokenSource::Env).await;
    Mock::given(method("GET"))
        .and(path("/rate_limit"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&h.server)
        .await;
    let csrf = h.csrf_token().await;

    let resp = h
        .post_form("/settings/token", "token=ghp_intruder", &csrf)
        .await;

    let body = body_string(resp).await;
    assert!(body.contains("cannot be replaced here"), "{body}");
    let slot = h.state.gh_slot();
    assert_eq!(slot.source, TokenSource::Env);
    assert_eq!(slot.hint.as_deref(), Some("5678"));
    let stored = h
        .state
        .db
        .call(|c| queries::get_setting(c, queries::GITHUB_TOKEN_KEY))
        .await
        .unwrap();
    assert_eq!(stored, None);
    h.server.verify().await;
}

#[tokio::test]
async fn replacing_the_token_without_csrf_is_rejected() {
    let h = harness_with_token("ghp_db_4321", TokenSource::Database).await;

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::post("/settings/token")
                .header("cookie", format!("wp_csrf_http={TOKEN}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("token=ghp_forged"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(h.state.gh_slot().hint.as_deref(), Some("4321"));
}

// ---------------------------------------------------------------------------
// POST /settings/schedule
// ---------------------------------------------------------------------------

/// The same harness with the schedule claimed by the environment.
async fn harness_with_cron(cron: &str) -> Harness {
    let mut h = harness().await;
    // `cfg` is not mutable through the `Arc`, so rebuild the state around a
    // config that carries the expression.
    let mut cfg = h.state.cfg.clone();
    cfg.cron_schedule = Some(cron.to_owned());
    let base: Url = h.server.uri().parse().unwrap();
    let state = Arc::new(AppState::new(
        Db::open_in_memory().unwrap(),
        cfg,
        Some(GhClient::new("t", base).unwrap()),
        Some("t"),
        TokenSource::Env,
    ));
    h.app = router(Arc::clone(&state));
    h.state = state;
    h
}

async fn stored_interval(h: &Harness) -> Option<String> {
    h.state
        .db
        .call(|c| queries::get_setting(c, queries::SYNC_INTERVAL_KEY))
        .await
        .unwrap()
}

#[tokio::test]
async fn saving_an_interval_persists_it_and_shows_it_back() {
    let h = harness().await;
    let token = h.csrf_token().await;

    let resp = h
        .post_form("/settings/schedule", "interval=6h", &token)
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.contains(r#"value="6h""#), "{body}");
    assert!(body.contains("Use the default"), "{body}");
    assert_eq!(stored_interval(&h).await.as_deref(), Some("6h"));
}

/// The harness router runs without a scheduler, which is also the shape of an
/// install whose boot-time start failed. The setting still has to save — it
/// takes effect on the next restart — so the panel says that rather than
/// reporting a failure to save.
#[tokio::test]
async fn saving_without_a_running_scheduler_still_stores_the_interval() {
    let h = harness().await;
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form("/settings/schedule", "interval=6h", &token)
            .await,
    )
    .await;
    assert!(body.contains("wp-notice-info"), "{body}");
    assert!(body.contains("next restart"), "{body}");
    assert!(body.contains("not scheduled"), "{body}");
    assert_eq!(stored_interval(&h).await.as_deref(), Some("6h"));
}

/// With a scheduler running, the save applies to it: the notice is a plain
/// success and the panel can name the next cycle.
#[tokio::test]
async fn saving_with_a_running_scheduler_applies_it_and_names_the_next_sync() {
    let h = harness().await;
    watchpost::schedule::start(Arc::clone(&h.state))
        .await
        .unwrap();
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form("/settings/schedule", "interval=6h", &token)
            .await,
    )
    .await;
    assert!(body.contains("wp-notice-success"), "{body}");
    assert!(!body.contains("not scheduled"), "{body}");
    // Six hours out, so the countdown reads in hours rather than the cron
    // default's minutes.
    assert!(body.contains("in 5h") || body.contains("in 6h"), "{body}");
}

/// Stored as typed, not as normalized: the field shows back what was written.
#[tokio::test]
async fn a_compound_interval_is_stored_exactly_as_it_was_typed() {
    let h = harness().await;
    let token = h.csrf_token().await;

    h.post_form("/settings/schedule", "interval=1h+30m", &token)
        .await;
    assert_eq!(stored_interval(&h).await.as_deref(), Some("1h 30m"));
}

/// A rejected value must change nothing: the previous schedule keeps running
/// and the field shows what was typed next to why it was refused.
#[tokio::test]
async fn a_rejected_interval_is_not_written() {
    let h = harness().await;
    let token = h.csrf_token().await;
    h.post_form("/settings/schedule", "interval=6h", &token)
        .await;

    for (raw, expected) in [
        ("interval=2m", "The shortest interval is 5m."),
        ("interval=14d", "The longest interval is 13d"),
        ("interval=banana", "is not a duration"),
    ] {
        let body = body_string(h.post_form("/settings/schedule", raw, &token).await).await;
        assert!(body.contains(expected), "{raw}: {body}");
        assert!(body.contains("wp-field-error"), "{raw}: {body}");
        assert_eq!(
            stored_interval(&h).await.as_deref(),
            Some("6h"),
            "{raw} must not have been written"
        );
    }
}

/// A setting with no way back to the default is a trap, so a blank field is a
/// reset rather than a validation failure.
#[tokio::test]
async fn a_blank_interval_returns_the_install_to_the_default() {
    let h = harness().await;
    let token = h.csrf_token().await;
    h.post_form("/settings/schedule", "interval=6h", &token)
        .await;

    let body = body_string(h.post_form("/settings/schedule", "interval=", &token).await).await;
    assert!(body.contains("hourly"), "{body}");
    assert!(!body.contains("Use the default"), "{body}");
    assert_eq!(stored_interval(&h).await, None);
}

/// The environment owns the schedule, so a POST from a stale page must not
/// write one. The panel it re-renders has no form, for the same reason the
/// token panel has none when `WATCHPOST_GITHUB_TOKEN` is set.
#[tokio::test]
async fn an_environment_schedule_cannot_be_replaced_from_a_browser() {
    let h = harness_with_cron("0 */10 * * * *").await;
    let token = h.csrf_token().await;

    let body = body_string(
        h.post_form("/settings/schedule", "interval=6h", &token)
            .await,
    )
    .await;
    assert!(body.contains("WATCHPOST_CRON"), "{body}");
    assert!(!body.contains(r#"name="interval""#), "{body}");
    assert_eq!(stored_interval(&h).await, None);
}

#[tokio::test]
async fn the_settings_page_renders_the_schedule_panel() {
    let h = harness().await;
    let body = body_string(h.get("/settings").await).await;

    assert!(body.contains(r#"id="schedule-panel""#), "{body}");
    assert!(body.contains(r#"name="interval""#), "{body}");
    assert!(body.contains("Next sync"), "{body}");
}

/// Three buttons all named "Save" read as "Save, Save, Save" in a
/// screenreader's button list. Each names what it saves, and the page is one
/// reading column rather than a stack of full-width bars.
#[tokio::test]
async fn every_save_button_names_what_it_saves() {
    let h = harness().await;
    h.seed(ID_A, REPO_A, true).await;

    let body = body_string(h.get("/settings").await).await;

    for name in [
        "Save start page",
        "Save charts",
        "Save interval",
        "Save selection",
    ] {
        assert_eq!(
            body.matches(&format!(">{name}</button>")).count(),
            1,
            "{name}: {body}"
        );
    }
    assert!(!body.contains(">Save</button>"), "{body}");
    assert!(
        body.contains(r#"<div class="wp-narrow"><header class="wp-page-header">"#),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// POST /settings/landing
// ---------------------------------------------------------------------------

async fn stored_landing(h: &Harness) -> Option<String> {
    h.state
        .db
        .call(|c| queries::get_setting(c, queries::LANDING_PAGE_KEY))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_settings_page_renders_the_start_page_panel() {
    let h = harness().await;

    let body = body_string(h.get("/settings").await).await;

    assert!(body.contains(r#"id="landing-panel""#), "{body}");
    assert!(body.contains(r#"hx-post="/settings/landing""#), "{body}");
    // Every nav destination is offered, and only the dashboard is preselected.
    assert!(
        body.contains(r#"<option value="repos" selected>Repositories</option>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<option value="analytics">Analytics</option>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<option value="settings">Settings</option>"#),
        "{body}"
    );
}

#[tokio::test]
async fn the_repositories_dashboard_is_the_start_page_until_one_is_chosen() {
    let h = harness().await;

    assert_eq!(stored_landing(&h).await, None);

    let body = body_string(h.get("/settings").await).await;
    assert_eq!(body.matches(" selected>").count(), 1, "{body}");
    assert!(
        body.contains(r#"<option value="repos" selected>"#),
        "{body}"
    );
}

#[tokio::test]
async fn choosing_a_start_page_persists_it_and_shows_it_back() {
    let h = harness().await;
    let csrf = h.csrf_token().await;

    let resp = h
        .post_form("/settings/landing", "page=analytics", &csrf)
        .await;

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(stored_landing(&h).await.as_deref(), Some("analytics"));
    let body = body_string(resp).await;
    assert!(body.contains("wp-notice-success"), "{body}");
    assert!(
        body.contains(r#"<option value="analytics" selected>Analytics</option>"#),
        "{body}"
    );
    assert_eq!(body.matches(" selected>").count(), 1, "{body}");
}

#[tokio::test]
async fn an_unknown_posted_start_page_changes_nothing() {
    // A <select> cannot submit this; a hand-crafted POST can. Re-render rather
    // than act on it, the way a stale schedule POST is re-rendered.
    let h = harness().await;
    let csrf = h.csrf_token().await;
    h.post_form("/settings/landing", "page=analytics", &csrf)
        .await;

    let resp = h
        .post_form("/settings/landing", "page=nowhere", &csrf)
        .await;

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(stored_landing(&h).await.as_deref(), Some("analytics"));
    let body = body_string(resp).await;
    assert!(!body.contains("wp-notice"), "{body}");
    assert!(
        body.contains(r#"<option value="analytics" selected>"#),
        "{body}"
    );
}

#[tokio::test]
async fn saving_the_start_page_without_csrf_is_rejected() {
    let h = harness().await;

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::post("/settings/landing")
                .header("cookie", format!("wp_csrf_http={TOKEN}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("page=analytics"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(stored_landing(&h).await, None);
}

// ---------------------------------------------------------------------------
// POST /settings/charts
// ---------------------------------------------------------------------------

async fn stored_hidden_charts(h: &Harness) -> Option<String> {
    h.state
        .db
        .call(|c| queries::get_setting(c, queries::HIDDEN_CHARTS_KEY))
        .await
        .unwrap()
}

/// The chart boxes in `body` that are ticked, by value.
fn ticked_charts(body: &str) -> Vec<&'static str> {
    ["forks", "watchers", "issues", "prs"]
        .into_iter()
        .filter(|slug| body.contains(&format!(r#"name="chart" value="{slug}" checked"#)))
        .collect()
}

#[tokio::test]
async fn every_optional_chart_is_ticked_until_one_is_switched_off() {
    let h = harness().await;

    let body = body_string(h.get("/settings").await).await;

    assert_eq!(stored_hidden_charts(&h).await, None);
    assert!(body.contains(r#"id="charts-panel""#), "{body}");
    assert_eq!(body.matches(r#"name="chart""#).count(), 4, "{body}");
    assert_eq!(ticked_charts(&body), ["forks", "watchers", "issues", "prs"]);
}

#[tokio::test]
async fn unticked_charts_are_stored_and_shown_back() {
    let h = harness().await;
    let csrf = h.csrf_token().await;

    let resp = h
        .post_form("/settings/charts", "chart=forks&chart=prs", &csrf)
        .await;

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        stored_hidden_charts(&h).await.as_deref(),
        Some("watchers,issues")
    );
    let fragment = body_string(resp).await;
    assert!(
        fragment.starts_with(r#"<div id="charts-panel""#),
        "{fragment}"
    );
    assert!(fragment.contains("wp-notice-success"), "{fragment}");
    assert_eq!(ticked_charts(&fragment), ["forks", "prs"]);
    // And the page agrees with the fragment.
    let page = body_string(h.get("/settings").await).await;
    assert_eq!(ticked_charts(&page), ["forks", "prs"]);
}

/// A form with no box ticked posts an empty body: every chart off. Ticking
/// them all again brings every one back.
#[tokio::test]
async fn all_charts_can_be_switched_off_and_on_again() {
    let h = harness().await;
    let csrf = h.csrf_token().await;

    let body = body_string(h.post_form("/settings/charts", "", &csrf).await).await;
    assert_eq!(ticked_charts(&body), Vec::<&str>::new());

    let all = "chart=forks&chart=watchers&chart=issues&chart=prs";
    let body = body_string(h.post_form("/settings/charts", all, &csrf).await).await;
    assert_eq!(ticked_charts(&body), ["forks", "watchers", "issues", "prs"]);
}

#[tokio::test]
async fn a_chart_nobody_offers_is_refused_and_changes_nothing() {
    let h = harness().await;
    let csrf = h.csrf_token().await;
    h.post_form(
        "/settings/charts",
        "chart=forks&chart=issues&chart=prs",
        &csrf,
    )
    .await;

    let resp = h
        .post_form("/settings/charts", "chart=forks&chart=stars", &csrf)
        .await;

    // 200, because htmx would not swap a 400 in.
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(stored_hidden_charts(&h).await.as_deref(), Some("watchers"));
    let body = body_string(resp).await;
    assert!(body.contains("Nothing was saved"), "{body}");
    assert!(!body.contains("stars"), "the value is not echoed: {body}");
    assert_eq!(ticked_charts(&body), ["forks", "issues", "prs"]);
}

#[tokio::test]
async fn saving_the_charts_without_csrf_is_rejected() {
    let h = harness().await;

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::post("/settings/charts")
                .header("cookie", format!("wp_csrf_http={TOKEN}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("chart=forks"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(stored_hidden_charts(&h).await, None);
}
