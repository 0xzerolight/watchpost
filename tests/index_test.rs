//! Router-level proofs for the dashboard at `GET /repos`.
//!
//! The load-bearing property here is the sparkline payload. Stars are a
//! snapshot metric stored one row per *observed* day, so a chart fed the raw
//! rows would draw a hole on every day the collector did not run. The embedded
//! `spark-data` island must therefore be a dense, carried-forward array — that
//! is what `sparkline_carries_forward` pins.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;
use url::Url;

use chrono_tz::Tz;
use watchpost::config::{Config, TokenSource};
use watchpost::db::{Db, queries};
use watchpost::gh_client::GhClient;
use watchpost::routes::router;
use watchpost::state::AppState;
use watchpost::types::{GhRepo, NewEvent, StatSnapshot};

const REPO_A: &str = "octo/aaa";
const REPO_B: &str = "octo/bbb";
const ID_A: i64 = 1;
const ID_B: i64 = 2;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    app: Router,
    state: Arc<AppState>,
}

/// No wiremock here: rendering the dashboard must never reach GitHub, so the
/// client is pointed at an address nothing listens on — a request would fail
/// the test rather than silently succeed.
fn harness() -> Harness {
    let base: Url = "http://127.0.0.1:1/".parse().unwrap();
    let cfg = Config {
        github_token: Some("t".into()),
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
        Some(GhClient::new("t", base).unwrap()),
        Some("t"),
        TokenSource::Env,
    ));
    Harness {
        app: router(Arc::clone(&state)),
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

    async fn seed_repo(&self, id: i64, name: &str, tracked: bool) {
        let repo: GhRepo = serde_json::from_value(json!({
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
        }))
        .unwrap();
        self.state
            .db
            .call(move |c| {
                queries::upsert_repo(c, &repo)?;
                queries::set_tracked(c, id, tracked)
            })
            .await
            .unwrap();
    }

    async fn seed_stats(&self, id: i64, date: String, stars: i64, forks: i64, issues: i64) {
        self.state
            .db
            .call(move |c| {
                queries::upsert_stats(
                    c,
                    id,
                    &date,
                    &StatSnapshot {
                        stars: Some(stars),
                        forks: Some(forks),
                        issues: Some(issues),
                        ..StatSnapshot::default()
                    },
                )
            })
            .await
            .unwrap();
    }

    async fn seed_stars(&self, id: i64, date: String, stars: i64) {
        self.state
            .db
            .call(move |c| {
                queries::upsert_stats(
                    c,
                    id,
                    &date,
                    &StatSnapshot {
                        stars: Some(stars),
                        ..StatSnapshot::default()
                    },
                )
            })
            .await
            .unwrap();
    }

    async fn seed_event(&self, id: i64, title: &str) {
        let event = NewEvent {
            repo_id: id,
            date: days_ago(1),
            title: title.to_owned(),
            notes: String::new(),
            url: None,
            kind: None,
        };
        self.state
            .db
            .call(move |c| queries::insert_event(c, &event).map(|_| ()))
            .await
            .unwrap();
    }

    async fn hide(&self, id: i64) {
        self.state
            .db
            .call(move |c| queries::mark_hidden(c, &[id]))
            .await
            .unwrap();
    }
}

fn days_ago(n: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(n))
        .format("%Y-%m-%d")
        .to_string()
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Every `spark-data` island on the page, parsed.
fn spark_payloads(body: &str) -> Vec<Vec<Option<i64>>> {
    const OPEN: &str = r#"<script type="application/json" class="spark-data">"#;
    body.split(OPEN)
        .skip(1)
        .map(|rest| {
            let json = rest.split("</script>").next().expect("island must close");
            serde_json::from_str(json).unwrap_or_else(|e| panic!("bad spark json {json:?}: {e}"))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lists_tracked_repos_with_counts() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    h.seed_stats(ID_A, days_ago(1), 137, 42, 7).await;
    h.seed_event(ID_A, "launched").await;
    h.seed_event(ID_A, "hn front page").await;

    let resp = h.get("/repos").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.starts_with("<!DOCTYPE html>"), "body was {body}");
    assert!(body.contains("octo/<wbr>aaa"), "body was {body}");
    // Name links through to the repo page.
    assert!(body.contains(r#"href="/repos/1""#), "body was {body}");
    // Latest-row stats, each rendered as its own value cell.
    assert!(body.contains("<strong>137</strong>"), "stars: {body}");
    assert!(body.contains("<strong>42</strong>"), "forks: {body}");
    assert!(body.contains("<strong>7</strong>"), "issues: {body}");
    // Event count.
    assert!(body.contains("2 events"), "body was {body}");
    // Sparkline hooks the client script binds to.
    assert!(
        body.contains(r#"<canvas class="spark">"#),
        "body was {body}"
    );
    assert_eq!(spark_payloads(&body).len(), 1, "body was {body}");
}

#[tokio::test]
async fn sparkline_carries_forward() {
    // Stars observed at -20d and -3d only. Every slot between them must hold
    // the earlier value, and the trailing slots the later one: a snapshot
    // metric has no gaps once it has been observed.
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    h.seed_stars(ID_A, days_ago(20), 100).await;
    h.seed_stars(ID_A, days_ago(3), 150).await;

    let body = body_string(h.get("/repos").await).await;
    let payloads = spark_payloads(&body);
    assert_eq!(payloads.len(), 1, "body was {body}");
    let spark = &payloads[0];

    assert_eq!(spark.len(), 30, "30d window: {spark:?}");
    // -20d is index 9 of a 30-slot window ending today (29 - 20).
    assert_eq!(spark[9], Some(100));
    assert_eq!(spark[26], Some(150));
    assert_eq!(spark[29], Some(150), "today carries the last value");

    // Null only *before* the first observation ever — never between two.
    let first = spark.iter().position(|v| v.is_some()).unwrap();
    assert!(
        spark[..first].iter().all(|v| v.is_none()),
        "leading slots must be null: {spark:?}"
    );
    assert!(
        spark[first..].iter().all(|v| v.is_some()),
        "no interior null allowed: {spark:?}"
    );
    // The carried value is present in the payload text, not just interpolated.
    assert!(
        spark[10..26].iter().all(|v| *v == Some(100)),
        "gap must carry 100: {spark:?}"
    );
}

/// "+50 stars · 30 days" has to hold thirty days of movement, the first of
/// them included. The line still draws thirty points: the level before them is
/// read for the caption alone.
#[tokio::test]
async fn the_sparkline_caption_counts_the_first_of_its_thirty_days() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    h.seed_stars(ID_A, days_ago(40), 100).await;
    h.seed_stars(ID_A, days_ago(29), 150).await;

    let body = body_string(h.get("/repos").await).await;

    assert!(body.contains(">+50 stars · 30 days<"), "{body}");
    assert_eq!(spark_payloads(&body)[0], vec![Some(150); 30]);
}

#[tokio::test]
async fn untracked_or_hidden_absent() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, false).await; // known but not tracked
    h.seed_repo(ID_B, REPO_B, true).await; // tracked, then hidden upstream
    h.seed_stats(ID_B, days_ago(1), 5, 1, 0).await;
    h.hide(ID_B).await;

    let body = body_string(h.get("/repos").await).await;

    assert!(!body.contains(REPO_A), "untracked repo leaked: {body}");
    assert!(!body.contains(REPO_B), "hidden repo leaked: {body}");
    // Card titles break after the slash; check that form too.
    assert!(
        !body.contains("octo/<wbr>aaa"),
        "untracked repo leaked: {body}"
    );
    assert!(
        !body.contains("octo/<wbr>bbb"),
        "hidden repo leaked: {body}"
    );
    // The hidden repo's stats must not leak either, card or no card.
    assert!(spark_payloads(&body).is_empty(), "body was {body}");
    // With nothing left to show, the page falls back to the empty state.
    assert!(
        body.contains("No repositories tracked yet — watchpost only collects the ones you pick."),
        "body was {body}"
    );
}

#[tokio::test]
async fn empty_state_links_settings() {
    let h = harness();

    let resp = h.get("/repos").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(
        body.contains("No repositories tracked yet — watchpost only collects the ones you pick."),
        "body was {body}"
    );
    assert!(
        body.contains(
            r#"<a class="wp-empty-cta" href="/settings#wp-repos">Pick repositories to track</a>"#
        ),
        "body was {body}"
    );
    // Nothing chart-shaped is rendered when there is nothing to chart.
    assert!(!body.contains("spark-data"), "body was {body}");
    assert!(!body.contains("<canvas"), "body was {body}");
}

/// A repo ticked a moment ago has nothing to draw. Its card says it is waiting
/// rather than showing a blank sparkline over dashes and "0 events".
#[tokio::test]
async fn a_repo_that_has_never_synced_waits_instead_of_showing_zeros() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;

    let body = body_string(h.get("/repos").await).await;

    assert!(body.contains("Waiting for first sync"), "{body}");
    assert!(!body.contains("spark-data"), "{body}");
    assert!(!body.contains("<strong>—</strong>"), "{body}");
    assert!(!body.contains("<strong>0</strong>"), "{body}");
    assert!(!body.contains("0 events"), "{body}");
    assert!(!body.contains("synced never"), "{body}");
    // This harness runs no scheduler, so there is no countdown to show.
    assert!(!body.contains("not scheduled"), "{body}");

    // The line's class is a hook into app.css; renaming either side alone
    // silently drops the rule.
    assert!(
        body.contains(r#"class="wp-card-waiting wp-muted""#),
        "{body}"
    );
    let css = body_string(h.get("/assets/app.css").await).await;
    assert!(css.contains(".wp-card-waiting {"), "no waiting-card rule");
}

#[tokio::test]
async fn last_error_renders_a_badge_with_the_message() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    h.state
        .db
        .call(|c| queries::record_sync_err(c, ID_A, "github 502", None))
        .await
        .unwrap();

    let body = body_string(h.get("/repos").await).await;

    assert!(body.contains("data-tooltip=\"github 502\""), "{body}");
    assert!(body.contains("wp-danger"), "body was {body}");
}

#[tokio::test]
async fn a_failed_sync_is_announced_above_the_cards() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    h.seed_repo(ID_B, REPO_B, true).await;
    h.state
        .db
        .call(|c| queries::record_sync_err(c, ID_A, "github 502", None))
        .await
        .unwrap();

    let body = body_string(h.get("/repos").await).await;

    let line = body
        .find("1 repository failed its last sync")
        .unwrap_or_else(|| panic!("no failure line in {body}"));
    assert!(line < body.find(r#"class="wp-cards""#).unwrap(), "{body}");
}

#[tokio::test]
async fn healthy_repos_draw_no_failure_line() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;

    let body = body_string(h.get("/repos").await).await;

    assert!(!body.contains("failed its last sync"), "{body}");
}

#[tokio::test]
async fn the_leaderboard_glyph_wraps_a_long_category_instead_of_clipping_it() {
    // Pico's tooltip is one unbroken line. The leaderboard glyph sits in a
    // table that scrolls inside its wrapper, and a stored category runs to a
    // hundred characters, so without this rule most of it was cut off.
    let h = harness();
    let css = body_string(h.get("/assets/app.css").await).await;
    let rule = css
        .split_once("\n.wp-leaders [data-tooltip]::before {")
        .unwrap_or_else(|| panic!("no leaderboard tooltip rule in app.css"))
        .1
        .split('}')
        .next()
        .unwrap();
    assert!(rule.contains("white-space: normal;"), "{rule}");
    assert!(rule.contains("max-width:"), "{rule}");
}

#[tokio::test]
async fn a_card_time_sits_above_the_stretched_link_so_its_exact_instant_shows() {
    // The title link's ::after covers the whole card. A footer <time> under
    // it never receives the hover, so its title, the exact instant, was lost.
    // `last_synced_at_renders_as_relative_time` pins the <time> itself.
    let h = harness();
    let css = body_string(h.get("/assets/app.css").await).await;
    let rule = css
        .split_once("\n.wp-card time {")
        .unwrap_or_else(|| panic!("no card time rule in app.css"))
        .1
        .split('}')
        .next()
        .unwrap();
    assert!(rule.contains("position: relative;"), "{rule}");
    assert!(rule.contains("z-index: 2;"), "{rule}");
}

#[tokio::test]
async fn last_synced_at_renders_as_relative_time() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    let at = (chrono::Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
    let at2 = at.clone();
    h.state
        .db
        .call(move |c| queries::record_sync_ok(c, ID_A, &at))
        .await
        .unwrap();

    let body = body_string(h.get("/repos").await).await;
    assert!(body.contains("3h ago"), "body was {body}");
    // The raw timestamp belongs in `datetime=`, where a machine can read it —
    // never as the text a dashboard asks a human to subtract from.
    assert!(
        !body.contains(&format!(">{at2}<")),
        "raw rfc3339 shown as text: {body}"
    );
    assert!(
        body.contains(&format!(r#"<time datetime="{at2}""#)),
        "exact instant lost: {body}"
    );
}

/// A failing query must produce a styled 500 that says nothing about the
/// storage behind it — no file path, no engine name, no sqlite message.
#[tokio::test]
async fn a_db_failure_is_a_page_not_a_stack_trace() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    h.state
        .db
        .call(|c| {
            c.execute_batch("DROP TABLE repo_stats")?;
            Ok(())
        })
        .await
        .unwrap();

    let resp = h.get("/repos").await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_string(resp).await;

    assert!(body.starts_with("<!DOCTYPE html>"), "body was {body}");
    assert!(body.contains("Something went wrong"), "body was {body}");
    assert!(!body.contains(".db"), "db path leaked: {body}");
    assert!(
        !body.to_lowercase().contains("sqlite"),
        "engine leaked: {body}"
    );
    assert!(!body.contains("repo_stats"), "schema leaked: {body}");
}

/// A repo name is user-controlled enough to be worth pinning: maud escapes it,
/// and the `spark-data` island must not be breakable by one either.
#[tokio::test]
async fn markup_escapes_repo_names() {
    let h = harness();
    h.seed_repo(ID_A, "octo/<script>alert(1)</script>", true)
        .await;

    let body = body_string(h.get("/repos").await).await;
    assert!(!body.contains("<script>alert(1)"), "body was {body}");
    assert!(body.contains("&lt;script&gt;"), "body was {body}");
}

/// The demotion, pinned at the router: the dashboard is the repos, and what
/// moved lives on /analytics.
#[tokio::test]
async fn the_dashboard_is_cards_only() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A, true).await;
    // Two days of moving stars, so the feed would have something to say.
    h.seed_stats(ID_A, days_ago(2), 137, 42, 7).await;
    h.seed_stats(ID_A, days_ago(1), 140, 42, 6).await;

    let body = body_string(h.get("/repos").await).await;

    assert!(!body.contains("Recent changes"), "body was {body}");
    assert!(!body.contains("wp-changes"), "body was {body}");
    // The feed's chip, not the words: the card's own caption says
    // "+3 stars · 30 days" about the same movement.
    assert!(!body.contains(">+3 stars</span>"), "body was {body}");
    // The cards it was burying are still there.
    assert!(body.contains(r#"class="wp-cards""#), "body was {body}");
    assert!(body.contains("octo/<wbr>aaa"), "body was {body}");
}

// ---------------------------------------------------------------------------
// The root, which is a redirector rather than a page
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_root_redirects_to_the_repositories_dashboard_by_default() {
    let h = harness();
    let resp = h.get("/").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/repos");
}

#[tokio::test]
async fn the_root_redirects_to_analytics_when_that_is_the_start_page() {
    let h = harness();
    h.state
        .db
        .call(|c| queries::set_setting(c, queries::LANDING_PAGE_KEY, "analytics"))
        .await
        .unwrap();

    let resp = h.get("/").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/analytics");
}

#[tokio::test]
async fn an_unknown_stored_start_page_still_opens_the_dashboard() {
    // A hand-edited database cannot strand the front page.
    let h = harness();
    h.state
        .db
        .call(|c| queries::set_setting(c, queries::LANDING_PAGE_KEY, "nowhere"))
        .await
        .unwrap();

    let resp = h.get("/").await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/repos");
}

#[tokio::test]
async fn the_root_redirect_is_never_stored_by_the_browser() {
    // A cached hop would make a changed setting look like it did nothing, and
    // only in the reporter's own profile. The security headers stamp
    // `cache-control` on `text/html` alone, and a redirect carries no content
    // type, so the handler has to say it itself.
    let h = harness();
    let resp = h.get("/").await;
    assert_eq!(resp.headers()["cache-control"], "no-store");
}

#[tokio::test]
async fn the_root_never_redirects_to_itself() {
    // The loop guard at router level: whatever is stored, the hop leaves "/".
    let h = harness();
    for stored in ["repos", "analytics", "settings", "/", "", "nonsense"] {
        h.state
            .db
            .call(move |c| queries::set_setting(c, queries::LANDING_PAGE_KEY, stored))
            .await
            .unwrap();
        let resp = h.get("/").await;
        assert_ne!(resp.headers()["location"], "/", "stored was {stored}");
    }
}

/// A repo read once draws a dot on its sparkline, by the same rule as the big
/// charts (`strandedPointRadius`), where a point radius of 0 left a 1px speck.
/// The rule lives only in app.js, which every page fetches from the router, so
/// this reads it there: no zero point radius anywhere, and the stranded-point
/// rule used twice, by the repo charts and by the sparkline.
#[tokio::test]
async fn a_lone_reading_draws_a_dot_on_its_sparkline() {
    let h = harness();
    let js = body_string(h.get("/assets/app.js").await).await;
    assert!(
        !js.contains("pointRadius: 0,"),
        "a sparkline still hides its points"
    );
    assert!(
        !js.contains("point: { radius: 0 }"),
        "a chart default still hides sparkline points"
    );
    assert!(
        js.matches("pointRadius: strandedPointRadius").count() >= 2,
        "the sparkline does not use the stranded-point rule"
    );
}
