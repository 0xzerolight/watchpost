//! Router-level proofs for the repo page at `GET /repos/{id}`.
//!
//! Four properties carry the weight here. The `#chart-data` island must be
//! dense — one slot per UTC day in the window for *every* series, so the
//! client can plot a category axis and land event markers on the right day.
//! It must also always span the repo's whole history whatever period is
//! selected, because the period selector zooms client-side over exactly this
//! payload. `downloads_total` must be GitHub's own sum, the newest reading's
//! rows carried across days with no read, while the downloads growth badge
//! counts what each asset gained. And the `days` query parameter is an
//! allowlist, not a clamp: junk
//! falls back to the default ("all") rather than 400ing or rendering an
//! arbitrary window.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;

use chrono_tz::Tz;
use watchpost::config::{Config, TokenSource};
use watchpost::db::{Db, queries};
use watchpost::gh_client::GhClient;
use watchpost::routes::router;
use watchpost::state::AppState;
use watchpost::types::{
    AssetSnapshot, GhRepo, NewEvent, PopularDay, Release, StatSnapshot, TrafficDay, TrafficKind,
};

const REPO_A: &str = "octo/aaa";
const ID_A: i64 = 1;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    app: Router,
    state: Arc<AppState>,
}

/// The GitHub client points at a dead address: rendering a repo page is a
/// read-only db operation and must never spend a request.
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

    /// A GET carrying htmx's `HX-Target` header, as a swap request would.
    async fn get_targeting(&self, uri: &str, target: &str) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("hx-target", target)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn seed_repo(&self, id: i64, name: &str) {
        self.seed_repo_with_homepage(id, name, "https://example.com/home")
            .await;
    }

    async fn seed_repo_with_homepage(&self, id: i64, name: &str, homepage: &str) {
        let repo: GhRepo = serde_json::from_value(json!({
            "id": id,
            "full_name": name,
            "description": "a repo",
            "homepage": homepage,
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
                queries::set_tracked(c, id, true)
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

    /// Forks, watchers, open issues and open PRs as read on `date`.
    async fn seed_counters(&self, id: i64, date: String, counters: [i64; 4]) {
        let [forks, watchers, issues, prs] = counters.map(Some);
        let snapshot = StatSnapshot {
            stars: None,
            forks,
            watchers,
            issues,
            prs,
        };
        self.state
            .db
            .call(move |c| queries::upsert_stats(c, id, &date, &snapshot))
            .await
            .unwrap();
    }

    /// The setting as the settings page stores it.
    async fn hide_charts(&self, slugs: &'static str) {
        self.state
            .db
            .call(move |c| queries::set_setting(c, queries::HIDDEN_CHARTS_KEY, slugs))
            .await
            .unwrap();
    }

    async fn seed_views(&self, id: i64, date: String, count: i64, uniques: i64) {
        self.state
            .db
            .call(move |c| {
                queries::upsert_traffic_days(
                    c,
                    id,
                    TrafficKind::Views,
                    &[TrafficDay {
                        timestamp: format!("{date}T00:00:00Z"),
                        count,
                        uniques,
                    }],
                )
            })
            .await
            .unwrap();
    }

    async fn seed_asset(&self, id: i64, date: String, tag: &str, asset: &str, downloads: i64) {
        self.seed_uploaded_asset(id, date, tag, asset, downloads, None)
            .await;
    }

    async fn seed_uploaded_asset(
        &self,
        id: i64,
        date: String,
        tag: &str,
        asset: &str,
        downloads: i64,
        created_at: Option<String>,
    ) {
        let snapshot = AssetSnapshot {
            release_tag: tag.to_owned(),
            asset_name: asset.to_owned(),
            download_count: downloads,
            created_at,
        };
        self.state
            .db
            .call(move |c| queries::upsert_release_assets(c, id, &date, &[snapshot]))
            .await
            .unwrap();
    }

    async fn seed_clones(&self, id: i64, date: String, count: i64, uniques: i64) {
        self.state
            .db
            .call(move |c| {
                queries::upsert_traffic_days(
                    c,
                    id,
                    TrafficKind::Clones,
                    &[TrafficDay {
                        timestamp: format!("{date}T00:00:00Z"),
                        count,
                        uniques,
                    }],
                )
            })
            .await
            .unwrap();
    }

    async fn seed_pulls(&self, id: i64, date: String, count: i64) {
        self.state
            .db
            .call(move |c| queries::upsert_container_pulls(c, id, &date, count))
            .await
            .unwrap();
    }

    /// `count` is what GitHub reports: the views of the 14 days up to `date`,
    /// not that day's own.
    async fn seed_referrer(&self, id: i64, date: String, name: &str, count: i64, uniques: i64) {
        let row = PopularDay {
            name: name.to_owned(),
            title: None,
            count,
            uniques,
        };
        self.state
            .db
            .call(move |c| queries::upsert_referrers(c, id, &date, &[row]))
            .await
            .unwrap();
    }

    async fn seed_path(&self, id: i64, date: String, path: &str, title: &str, count: i64) {
        let row = PopularDay {
            name: path.to_owned(),
            title: Some(title.to_owned()),
            count,
            uniques: 2,
        };
        self.state
            .db
            .call(move |c| queries::upsert_paths(c, id, &date, &[row]))
            .await
            .unwrap();
    }

    async fn seed_event(&self, id: i64, date: String, title: &str, kind: Option<&str>, url: &str) {
        let event = NewEvent {
            repo_id: id,
            date,
            title: title.to_owned(),
            notes: String::new(),
            url: Some(url.to_owned()),
            kind: kind.map(str::to_owned),
        };
        self.state
            .db
            .call(move |c| queries::insert_event(c, &event).map(|_| ()))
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
    let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn island(body: &str, id: &str) -> Value {
    let open = format!(r#"<script type="application/json" id="{id}">"#);
    let rest = body
        .split(&open)
        .nth(1)
        .unwrap_or_else(|| panic!("no {id} island in {body}"));
    let json = rest.split("</script>").next().expect("island must close");
    serde_json::from_str(json).unwrap_or_else(|e| panic!("bad {id} json {json:?}: {e}"))
}

fn series(payload: &Value, name: &str) -> Vec<Option<i64>> {
    serde_json::from_value(payload["series"][name].clone())
        .unwrap_or_else(|e| panic!("series {name} missing/ill-shaped: {e}"))
}

fn labels(payload: &Value) -> Vec<String> {
    serde_json::from_value(payload["labels"].clone()).expect("labels missing/ill-shaped")
}

/// The last `n` values of a series. The payload always spans the whole history
/// (the client zooms by slicing it), so a test about a handful of recent days
/// asserts on its tail rather than on the whole array.
fn tail(values: &[Option<i64>], n: usize) -> Vec<Option<i64>> {
    values[values.len() - n..].to_vec()
}

/// Position of `needle` in `haystack`, for asserting relative row order.
fn at(haystack: &str, needle: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not found in {haystack}"))
}

// ---------------------------------------------------------------------------
// Chart payload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chart_payload_is_dense_across_every_series() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(100), 9).await;
    h.seed_stars(ID_A, days_ago(3), 12).await;
    h.seed_views(ID_A, days_ago(2), 5, 3).await;
    h.seed_asset(ID_A, days_ago(2), "v1", "app.bin", 7).await;

    let body = body_string(h.get("/repos/1?days=30").await).await;
    let payload = island(&body, "chart-data");

    // `days` is the zoom the client opens on; the data is the whole history
    // regardless, so a 30-day selection still ships 101 days of it.
    assert_eq!(payload["days"], json!(30));
    let labels = labels(&payload);
    assert_eq!(labels.len(), 101);
    assert_eq!(labels[0], days_ago(100));
    assert_eq!(labels[100], days_ago(0));

    for name in [
        "stars",
        "views_count",
        "views_uniques",
        "clones_count",
        "clones_uniques",
        "downloads_total",
        "pulls_total",
    ] {
        assert_eq!(
            series(&payload, name).len(),
            101,
            "series {name} must be dense: {payload}"
        );
    }
}

#[tokio::test]
async fn stars_carry_forward_while_traffic_keeps_its_gaps() {
    // Backfill shape: stars observed on two days only. Stars must have no
    // interior hole; views, a rate metric, must keep every one of theirs.
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(6), 100).await;
    h.seed_stars(ID_A, days_ago(2), 140).await;
    h.seed_views(ID_A, days_ago(6), 5, 3).await;
    h.seed_views(ID_A, days_ago(2), 8, 4).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    let payload = island(&body, "chart-data");

    // The payload spans the whole history (floored at 30 days); the selected
    // week is its tail, which is what the client slices to.
    assert_eq!(
        tail(&series(&payload, "stars"), 7),
        vec![
            Some(100),
            Some(100),
            Some(100),
            Some(100),
            Some(140),
            Some(140),
            Some(140)
        ]
    );
    assert_eq!(
        tail(&series(&payload, "views_count"), 7),
        vec![Some(5), None, None, None, Some(8), None, None]
    );
    assert_eq!(
        tail(&series(&payload, "views_uniques"), 7),
        vec![Some(3), None, None, None, Some(4), None, None]
    );
    // Nothing was observed before the week, so the days ahead of it are gaps
    // for a rate metric and null for stars until the first observation.
    assert_eq!(series(&payload, "stars").len(), 30);
    assert!(
        series(&payload, "stars")[..23].iter().all(Option::is_none),
        "stars was {:?}",
        series(&payload, "stars")
    );
}

#[tokio::test]
async fn stars_seed_from_the_first_observation() {
    // The window opens on the only observation, and every slot after it
    // carries the value forward — no holes.
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(200), 42).await;

    let payload = island(
        &body_string(h.get("/repos/1?days=7").await).await,
        "chart-data",
    );
    assert_eq!(series(&payload, "stars"), vec![Some(42); 201]);
}

#[tokio::test]
async fn downloads_total_carries_the_newest_snapshot_across_gaps() {
    // Every read lists every asset, so a day's total is the sum of that day's
    // rows, and a day with no read carries the previous total. An asset gone
    // from a later read was renamed or deleted on GitHub and stops counting.
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_asset(ID_A, days_ago(5), "v1", "app.bin", 10).await;
    h.seed_asset(ID_A, days_ago(3), "v1", "app.bin", 12).await;
    h.seed_asset(ID_A, days_ago(3), "v2", "other.bin", 5).await;
    h.seed_asset(ID_A, days_ago(1), "v1", "app.bin", 30).await;
    h.seed_asset(ID_A, days_ago(1), "v2", "other2.bin", 5).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    let downloads = series(&island(&body, "chart-data"), "downloads_total");

    assert_eq!(
        tail(&downloads, 7),
        vec![
            None,     // -6d: nothing observed yet
            Some(10), // -5d: app.bin 10
            Some(10), // -4d: carried
            Some(17), // -3d: app.bin 12 + other.bin 5
            Some(17), // -2d: carried
            Some(35), // -1d: app.bin 30 + other.bin renamed, counted once
            Some(35), // today: carried
        ]
    );
}

/// Seven days of growth hold seven days of movement: what a counter gained on
/// the first of them is measured against the level before it.
#[tokio::test]
async fn a_tiles_growth_counts_the_first_day_of_the_window() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_pulls(ID_A, days_ago(20), 40).await;
    h.seed_pulls(ID_A, days_ago(6), 140).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    assert!(
        body.contains(r#"<span data-period-value="7" class="wp-delta wp-delta-up">+100</span>"#),
        "{body}"
    );
}

#[tokio::test]
async fn downloads_total_carries_from_the_first_asset_observation() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_asset(ID_A, days_ago(60), "v1", "app.bin", 400).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    // A release row is an observation like any other, so "all" starts there.
    assert_eq!(
        series(&island(&body, "chart-data"), "downloads_total"),
        vec![Some(400); 61]
    );
}

/// Moving a release's assets to another repo takes them off this repo's
/// release list. The total follows GitHub, so it drops; the growth badge
/// counts what the remaining assets gained, so the move does not read as
/// minus that many downloads.
#[tokio::test]
async fn a_release_that_leaves_drops_the_total_but_not_the_growth() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_asset(ID_A, days_ago(3), "resources", "data.zip", 1000)
        .await;
    h.seed_asset(ID_A, days_ago(3), "v2", "app.bin", 10).await;
    // -1d: `resources` has moved out, `v2` gained five downloads.
    h.seed_asset(ID_A, days_ago(1), "v2", "app.bin", 15).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    let downloads = series(&island(&body, "chart-data"), "downloads_total");

    assert_eq!(
        tail(&downloads, 4),
        vec![Some(1010), Some(1010), Some(15), Some(15)]
    );
    assert!(
        body.contains(r#"<strong class="wp-kpi-value">15</strong>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<span data-period-value="7" class="wp-delta wp-delta-up">+5</span>"#),
        "{body}"
    );
    // The two disagree, so the page says why: 1,010 + 5 - 1,000 = 15.
    assert!(
        body.contains(r#"data-period-value="7">Removed release files took 1,000 downloads off"#),
        "{body}"
    );
}

/// A release published yesterday at 08:54 is first read holding everything
/// it collected until the day's last reading. Those are downloads, not a
/// baseline: the badge counts them with the older release's.
#[tokio::test]
async fn a_new_release_moves_the_growth_badge_by_its_first_days_downloads() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    let old = Some(format!("{}T11:08:00Z", days_ago(30)));
    let new = Some(format!("{}T08:54:00Z", days_ago(1)));
    h.seed_uploaded_asset(ID_A, days_ago(2), "v3.7.0", "app.exe", 100, old.clone())
        .await;
    h.seed_uploaded_asset(ID_A, days_ago(1), "v3.7.0", "app.exe", 105, old)
        .await;
    h.seed_uploaded_asset(ID_A, days_ago(1), "v3.8.0", "app.exe", 11, new)
        .await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    assert!(
        body.contains(r#"<span data-period-value="7" class="wp-delta wp-delta-up">+16</span>"#),
        "{body}"
    );
}

/// A repo's very first release: there is no earlier reading for the badge to
/// measure from, and the feed counts the whole first day, so the badge must.
#[tokio::test]
async fn a_repos_first_release_shows_its_first_days_downloads_as_growth() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    let uploaded = Some(format!("{}T09:00:00Z", days_ago(1)));
    h.seed_uploaded_asset(ID_A, days_ago(1), "v1.0.0", "app.bin", 500, uploaded)
        .await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    assert!(
        body.contains(r#"<span data-period-value="7" class="wp-delta wp-delta-up">+500</span>"#),
        "{body}"
    );
}

/// Nobody read the releases during the week, so how many downloads it gained
/// is unknown. The month that does hold readings still has its figure.
#[tokio::test]
async fn a_window_with_no_release_reading_claims_no_download_growth() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_asset(ID_A, days_ago(20), "v1", "app.bin", 10).await;
    h.seed_asset(ID_A, days_ago(12), "v1", "app.bin", 14).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    assert!(
        body.contains(
            r#"<span data-period-value="7" class="wp-delta wp-muted">—</span><span data-period-value="30" hidden class="wp-delta wp-delta-up">+4</span>"#
        ),
        "{body}"
    );
}

#[tokio::test]
async fn pulls_total_carries_forward() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_pulls(ID_A, days_ago(5), 40).await;
    h.seed_pulls(ID_A, days_ago(2), 70).await;

    let body = body_string(h.get("/repos/1").await).await;
    let payload = island(&body, "chart-data");
    let pulls = series(&payload, "pulls_total");
    assert_eq!(
        tail(&pulls, 6),
        vec![
            Some(40), // -5d: first observation
            Some(40), // -4d: carried
            Some(40), // -3d: carried
            Some(70), // -2d: new reading
            Some(70), // -1d: carried
            Some(70), // today: carried
        ]
    );
    // The window is floored at a month; everything before the first
    // observation stays a genuine gap.
    assert!(pulls[..pulls.len() - 6].iter().all(Option::is_none));
    assert!(body.contains("Container pulls"), "card missing: {body}");
    assert!(body.contains("chart_pulls"), "canvas missing: {body}");
}

/// A blank axis-less pane says nothing: a card whose series was never
/// observed is not rendered at all.
#[tokio::test]
async fn empty_chart_cards_are_hidden() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(3), 12).await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(body.contains("chart_stars"), "body was {body}");
    for canvas in [
        "chart_views",
        "chart_clones",
        "chart_downloads",
        "chart_pulls",
    ] {
        assert!(!body.contains(canvas), "{canvas} must be hidden: {body}");
    }
    // The payload still carries every series, dense at the window's length
    // (floored at a month) — the client zooms over it and skips canvases
    // that are not on the page.
    let payload = island(&body, "chart-data");
    let len = labels(&payload).len();
    assert_eq!(series(&payload, "pulls_total").len(), len);
    assert_eq!(series(&payload, "downloads_total").len(), len);
}

/// Forks, watchers, open issues and open PRs with their canvas ids and the
/// slugs the setting stores, which are also their names in the payload.
const OPTIONAL: [(&str, &str); 4] = [
    ("forks", "chart_forks"),
    ("watchers", "chart_watchers"),
    ("issues", "chart_issues"),
    ("prs", "chart_prs"),
];

/// Levels like stars: flat across a gap between two syncs, `null` before the
/// first reading, and an observed zero is a zero.
#[tokio::test]
async fn the_optional_charts_carry_their_level_across_gaps() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(6), 10).await;
    h.seed_counters(ID_A, days_ago(4), [4, 2, 1, 0]).await;
    h.seed_counters(ID_A, days_ago(1), [5, 2, 0, 3]).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    let payload = island(&body, "chart-data");
    let len = labels(&payload).len();
    for ((name, canvas), [before, after]) in
        OPTIONAL.into_iter().zip([[4, 5], [2, 2], [1, 0], [0, 3]])
    {
        let values = series(&payload, name);
        assert_eq!(values.len(), len, "{name} is not dense");
        assert_eq!(
            tail(&values, 6),
            [
                None,
                Some(before),
                Some(before),
                Some(before),
                Some(after),
                Some(after)
            ],
            "{name}"
        );
        assert!(
            body.contains(&format!(r#"data-kpi-tile="{canvas}""#)),
            "{canvas}: {body}"
        );
        assert!(
            body.contains(&format!(r#"<canvas id="{canvas}""#)),
            "{canvas}: {body}"
        );
    }
}

/// A chart switched off in Settings is gone from the page: no tile, no panel,
/// and no series in the island. The other three stay.
#[tokio::test]
async fn a_chart_switched_off_is_absent_from_the_markup_and_the_payload() {
    for (off, off_canvas) in OPTIONAL {
        let h = harness();
        h.seed_repo(ID_A, REPO_A).await;
        h.seed_stars(ID_A, days_ago(3), 10).await;
        h.seed_counters(ID_A, days_ago(2), [4, 3, 2, 1]).await;
        h.hide_charts(off).await;

        let body = body_string(h.get("/repos/1").await).await;
        let payload = island(&body, "chart-data");
        assert!(!body.contains(off_canvas), "{off}: {body}");
        assert!(payload["series"].get(off).is_none(), "{off}: {payload}");
        for (on, canvas) in OPTIONAL.into_iter().filter(|(name, _)| *name != off) {
            assert!(body.contains(canvas), "{on} with {off} off: {body}");
            assert!(payload["series"].get(on).is_some(), "{on}: {payload}");
        }
    }
}

/// All four off leaves the page as it was before they existed, with no empty
/// second row.
#[tokio::test]
async fn every_optional_chart_can_be_off_at_once() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(3), 10).await;
    h.seed_counters(ID_A, days_ago(2), [4, 3, 2, 1]).await;
    h.hide_charts("forks,watchers,issues,prs").await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(!body.contains("wp-kpis-more"), "{body}");
    for (_, canvas) in OPTIONAL {
        assert!(!body.contains(canvas), "{canvas}: {body}");
    }
    assert!(
        body.contains(r#"data-kpi-tile="chart_stars" aria-pressed="true""#),
        "{body}"
    );
}

/// The KPI row is server truth: real figures in the markup for the requested
/// period, correct with JS off, tiles only for observed metrics.
#[tokio::test]
async fn kpi_row_ships_server_rendered_figures() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(3), 100).await;
    h.seed_stars(ID_A, days_ago(1), 140).await;

    let body = body_string(h.get("/repos/1").await).await;
    // The stars tile is the default: pressed, its hero panel not hidden.
    assert!(
        body.contains(r#"data-kpi-tile="chart_stars" aria-pressed="true""#),
        "body was {body}"
    );
    assert!(
        body.contains(r#"<div class="wp-hero-chart" data-kpi-panel="chart_stars">"#),
        "body was {body}"
    );
    // The level is in the markup itself: 140 stars. The default period is
    // "All", which carries no movement badge — over the whole history that
    // figure is the level again.
    assert!(
        body.contains(r#"<strong class="wp-kpi-value">140</strong>"#),
        "body was {body}"
    );
    assert!(
        !body.contains(r#"data-period-value="-1" class="wp-delta"#),
        "body was {body}"
    );
    // No views tile — nothing observed there.
    assert!(!body.contains(r#"data-kpi-tile="chart_views""#), "{body}");
}

/// A real window still carries the movement badge "All" leaves off.
#[tokio::test]
async fn a_chosen_period_shows_its_growth_badge() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(3), 100).await;
    h.seed_stars(ID_A, days_ago(1), 140).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;

    assert!(
        body.contains(r#"<span data-period-value="7" class="wp-delta wp-delta-up">+40</span>"#),
        "body was {body}"
    );
}

/// The captions are server truth like the figures: the selected period's
/// shows with JS off, and at All each tile names the day its series starts.
#[tokio::test]
async fn kpi_tiles_say_what_each_figure_covers() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(40), 100).await;
    h.seed_stars(ID_A, days_ago(1), 140).await;
    h.seed_views(ID_A, days_ago(2), 5, 3).await;

    let body = body_string(h.get("/repos/1?days=30").await).await;
    assert!(
        body.contains(r#"<span data-period-value="30" class="wp-delta wp-delta-up">+40</span>"#),
        "{body}"
    );
    assert_eq!(
        body.matches(r#"<span data-period-value="30" class="wp-kpi-caption">in 30 days</span>"#)
            .count(),
        2,
        "{body}"
    );

    let all = body_string(h.get("/repos/1?days=-1").await).await;
    assert!(
        all.contains(&format!(
            r#"<span data-period-value="-1" class="wp-kpi-caption">since <time datetime="{}">"#,
            days_ago(40)
        )),
        "{all}"
    );
    assert!(
        all.contains(&format!(
            r#"<span data-period-value="-1" class="wp-kpi-caption">since <time datetime="{}">"#,
            days_ago(2)
        )),
        "{all}"
    );
}

#[tokio::test]
async fn pulls_only_repo_charts_from_first_pull_observation() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_pulls(ID_A, days_ago(60), 400).await;

    let body = body_string(h.get("/repos/1?days=7").await).await;
    // A pull row is an observation like any other, so "all" starts there —
    // not at the 30-day floor, and not at the empty state.
    let payload = island(&body, "chart-data");
    assert_eq!(labels(&payload).len(), 61);
    assert_eq!(series(&payload, "pulls_total"), vec![Some(400); 61]);
    assert!(!body.contains("No metrics yet"), "body was {body}");
}

// ---------------------------------------------------------------------------
// Period selection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn days_defaults_to_all() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(120), 3).await;

    let payload = island(&body_string(h.get("/repos/1").await).await, "chart-data");
    // A bare URL opens on everything watchpost has for the repo.
    assert_eq!(payload["days"], json!(-1));
    assert_eq!(labels(&payload).len(), 121);
    assert_eq!(series(&payload, "stars").len(), 121);
}

#[tokio::test]
async fn invalid_days_falls_back_to_all() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    // One observation, so the page charts rather than renders its empty state.
    h.seed_stars(ID_A, days_ago(10), 3).await;

    // Unparseable, off-allowlist, and out-of-range all take the default —
    // the parameter is an allowlist, not a clamp.
    for query in ["days=abc", "days=45", "days=100000", "days=", "days=0"] {
        let payload = island(
            &body_string(h.get(&format!("/repos/1?{query}")).await).await,
            "chart-data",
        );
        assert_eq!(payload["days"], json!(-1), "{query} should fall back");
    }
}

#[tokio::test]
async fn the_payload_spans_all_history_whatever_period_is_asked_for() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;

    // A repo observed for the first time today spans one day; the window has a
    // floor, so the page is never a single empty column.
    h.seed_stars(ID_A, days_ago(0), 1).await;
    let payload = island(
        &body_string(h.get("/repos/1?days=-1").await).await,
        "chart-data",
    );
    assert_eq!(payload["days"], json!(-1));
    assert_eq!(labels(&payload).len(), 30);

    // With history, the payload reaches back to the first observed row — and a
    // narrower period does not shorten it, because the selector is a
    // client-side zoom over exactly these arrays.
    h.seed_stars(ID_A, days_ago(400), 3).await;
    for (query, expected_days) in [("days=-1", json!(-1)), ("days=90", json!(90))] {
        let payload = island(
            &body_string(h.get(&format!("/repos/1?{query}")).await).await,
            "chart-data",
        );
        assert_eq!(payload["days"], expected_days, "{query}");
        assert_eq!(labels(&payload).len(), 401, "{query}");
        assert_eq!(series(&payload, "stars").len(), 401, "{query}");
    }
}

#[tokio::test]
async fn period_select_zooms_client_side() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(10), 3).await;

    let body = body_string(h.get("/repos/1?days=30").await).await;
    // No htmx and no inline handler on the select: the data attribute is what
    // app.js's delegated `change` listener matches, and switching period
    // re-renders from the payload already on the page.
    assert!(
        body.contains(r#"<select id="wp-period" name="days" data-period-select>"#),
        "body was {body}"
    );
    assert!(!body.contains("onchange"), "body was {body}");
    // A shared `?days=` URL still opens on that period.
    assert!(
        body.contains(r#"<option value="30" selected>"#),
        "body was {body}"
    );
    assert_eq!(body.matches(" selected>").count(), 1, "body was {body}");
}

#[tokio::test]
async fn a_repo_with_nothing_observed_shows_an_empty_state_instead_of_charts() {
    // Every series is null end to end, so four empty panes and a zoom control
    // over nothing would all be furniture. The section keeps its heading.
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(
        body.contains("No metrics yet — charts appear after the first sync."),
        "body was {body}"
    );
    assert!(!body.contains(r#"id="chart-data""#), "body was {body}");
    assert!(!body.contains(r#"id="wp-period""#), "body was {body}");
    assert!(!body.contains("chart_stars"), "body was {body}");
    assert!(body.contains("<h2>Metrics</h2>"), "body was {body}");
    // The rest of the page is still there.
    assert!(body.contains(r#"id="events-section""#), "body was {body}");
}

#[tokio::test]
async fn homepage_with_non_http_scheme_is_not_rendered() {
    let h = harness();
    h.seed_repo_with_homepage(ID_A, REPO_A, "javascript:alert(1)")
        .await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(
        !body.contains("href=\"javascript:"),
        "javascript: href rendered: {body}"
    );
    assert!(
        !body.contains("javascript:alert(1)"),
        "unsafe homepage rendered: {body}"
    );
}

// ---------------------------------------------------------------------------
// Fragment dispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_page_when_htmx_does_not_ask_for_a_fragment() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    // Every source seeded: the full page shows every card, and a card with
    // nothing observed would be hidden.
    h.seed_stars(ID_A, days_ago(10), 3).await;
    h.seed_views(ID_A, days_ago(2), 5, 3).await;
    h.seed_clones(ID_A, days_ago(2), 2, 1).await;
    h.seed_asset(ID_A, days_ago(2), "v1", "app.bin", 7).await;
    h.seed_pulls(ID_A, days_ago(2), 40).await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(body.starts_with("<!DOCTYPE html>"), "body was {body}");
    assert!(body.contains(REPO_A), "body was {body}");
    assert!(body.contains("a repo"), "description missing: {body}");
    assert!(
        body.contains(r#"href="https://example.com/home""#),
        "homepage link missing: {body}"
    );
    assert!(body.contains(r#"id="chart-data""#), "body was {body}");
    assert!(body.contains(r#"id="events-section""#), "body was {body}");
    for canvas in [
        "chart_stars",
        "chart_views",
        "chart_clones",
        "chart_downloads",
        "chart_pulls",
    ] {
        assert!(body.contains(canvas), "{canvas} missing: {body}");
    }
    // The page hands the charts their data and nothing else: no body-level
    // script calls into app.js, which boots itself on DOMContentLoaded.
    assert!(!body.contains("watchpost."), "body was {body}");
    // Not one inline script anywhere, which is what `script-src 'self'` costs:
    // a new inline block would be dead in the browser and silent in every test
    // but this one.
    assert_eq!(body.matches("<script>").count(), 0, "body was {body}");
}

#[tokio::test]
async fn the_retired_period_scope_target_gets_the_whole_page() {
    // Nothing on the page asks for this fragment any more — the period
    // selector zooms in the browser. A stale bookmark or an extension replaying
    // the old header must still get a valid response, so the unknown target
    // falls through to the full page rather than 404ing.
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;

    let resp = h.get_targeting("/repos/1?days=7", "period-scope").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    assert!(body.starts_with("<!DOCTYPE html>"), "body was {body}");
    assert!(!body.contains(r#"id="period-scope""#), "body was {body}");
}

#[tokio::test]
async fn table_targets_return_only_that_table() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_referrer(ID_A, days_ago(1), "google", 5, 4).await;
    h.seed_path(ID_A, days_ago(1), "/docs", "Docs page", 9)
        .await;

    // The full page wraps each table in a scroll container; the fragment must
    // be the bare table, or every sort click nests another wrapper inside the
    // one already on the page.
    let full = body_string(h.get("/repos/1").await).await;
    assert_eq!(
        full.matches(r#"<div class="overflow-auto wp-table-wrap"><table id="#)
            .count(),
        2,
        "full was {full}"
    );

    let refs = body_string(h.get_targeting("/repos/1", "#refs-table").await).await;
    assert!(refs.starts_with(r#"<table id="refs-table""#), "{refs}");
    assert!(refs.contains("google"), "refs was {refs}");
    assert!(!refs.contains("chart-data"), "refs was {refs}");
    assert!(!refs.contains("wp-table-wrap"), "refs was {refs}");
    assert!(!refs.contains(r#"id="paths-table""#), "refs was {refs}");

    let paths = body_string(h.get_targeting("/repos/1", "paths-table").await).await;
    assert!(paths.starts_with(r#"<table id="paths-table""#), "{paths}");
    assert!(paths.contains("/docs"), "paths was {paths}");
    assert!(paths.contains("Docs page"), "paths was {paths}");
    assert!(!paths.contains(r#"id="refs-table""#), "paths was {paths}");
}

// ---------------------------------------------------------------------------
// Popular tables
// ---------------------------------------------------------------------------

#[tokio::test]
async fn referrer_sort_params_round_trip_and_flip_the_order() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_referrer(ID_A, days_ago(1), "google", 5, 9).await;
    h.seed_referrer(ID_A, days_ago(1), "reddit", 20, 2).await;

    // Default: busiest first.
    let body = body_string(h.get("/repos/1").await).await;
    assert!(at(&body, "reddit") < at(&body, "google"), "body was {body}");

    // Ascending flips it.
    let asc = body_string(h.get("/repos/1?rsort=count&rdir=asc").await).await;
    assert!(at(&asc, "google") < at(&asc, "reddit"), "asc was {asc}");
    assert!(asc.contains(r#"aria-sort="ascending""#), "asc was {asc}");

    // Uniques is its own column, ordered independently of count.
    let uniques = body_string(h.get("/repos/1?rsort=uniques&rdir=desc").await).await;
    assert!(
        at(&uniques, "google") < at(&uniques, "reddit"),
        "uniques was {uniques}"
    );

    // Junk sort/dir values fall back rather than 400.
    let junk = body_string(h.get("/repos/1?rsort=drop%20table&rdir=sideways").await).await;
    assert!(at(&junk, "reddit") < at(&junk, "google"), "junk was {junk}");

    // Sort links re-state the selected period: hx-replace-url rewrites the
    // whole address bar, so a link without it would make a reload after
    // sorting reopen at All. The tables themselves stay all-time regardless.
    let sorted_fragment = body_string(h.get_targeting("/repos/1?days=7", "refs-table").await).await;
    // maud escapes the separator, so the marker is `&amp;days=7` in markup.
    assert!(sorted_fragment.contains("days=7"), "{sorted_fragment}");
    assert!(
        sorted_fragment.contains("rsort=uniques"),
        "{sorted_fragment}"
    );
    assert!(
        sorted_fragment.contains(r#"hx-replace-url="true""#),
        "{sorted_fragment}"
    );

    // At the default period the links carry no days at all: the address only
    // ever names a period the user actually picked.
    assert!(!junk.contains("days="), "junk was {junk}");
}

#[tokio::test]
async fn popular_tables_are_all_time() {
    // Rows far older than any chart period still count: the tables no longer
    // share the charts' window, and GitHub's own referrer data is a rolling
    // fortnight that a narrow window would empty.
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_referrer(ID_A, days_ago(400), "ancient.example", 7, 3)
        .await;
    h.seed_path(ID_A, days_ago(400), "/old-post", "Old post", 4)
        .await;
    h.seed_referrer(ID_A, days_ago(1), "google", 2, 1).await;

    for query in ["", "?days=7", "?days=-1"] {
        let body = body_string(h.get(&format!("/repos/1{query}")).await).await;
        assert!(body.contains("ancient.example"), "{query}: {body}");
        assert!(body.contains("/old-post"), "{query}: {body}");
        // Ordered by the all-time count, so the old row outranks the recent one.
        assert!(
            at(&body, "ancient.example") < at(&body, "google"),
            "{query}: {body}"
        );
    }
}

#[tokio::test]
async fn path_sort_is_independent_of_the_referrer_sort() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_referrer(ID_A, days_ago(1), "google", 5, 9).await;
    h.seed_referrer(ID_A, days_ago(1), "reddit", 20, 2).await;
    h.seed_path(ID_A, days_ago(1), "/aaa", "First", 1).await;
    h.seed_path(ID_A, days_ago(1), "/zzz", "Last", 9).await;

    let body = body_string(h.get("/repos/1?psort=path&pdir=asc").await).await;
    assert!(at(&body, "/aaa") < at(&body, "/zzz"), "body was {body}");
    // The referrer table keeps its own default ordering.
    assert!(at(&body, "reddit") < at(&body, "google"), "body was {body}");
}

/// The tables ignore the period, and say so: the note under the heading
/// names the span they cover and is the same at every period. Past ten rows
/// the rest render with the disclosure hook, both on the page and in a sort
/// fragment.
#[tokio::test]
async fn traffic_sources_say_they_are_all_time_and_mark_rows_past_ten() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_views(ID_A, days_ago(20), 5, 3).await;
    for i in 0..12 {
        h.seed_referrer(ID_A, days_ago(1), &format!("site{i:02}.example"), 50 - i, 1)
            .await;
    }

    for query in ["", "?days=7"] {
        let body = body_string(h.get(&format!("/repos/1{query}")).await).await;
        assert!(body.contains("<h2>Traffic sources</h2>"), "{query}: {body}");
        assert!(
            body.contains(&format!(
                r#"All time since <time datetime="{}">"#,
                days_ago(20)
            )),
            "{query}: {body}"
        );
        assert!(
            body.contains("not affected by the period above. Uniques is a peak, never a total."),
            "{query}: {body}"
        );
        assert!(
            body.contains(r#"<div class="wp-split">"#),
            "{query}: {body}"
        );
        assert_eq!(
            body.matches(r#"<tr class="wp-more-row">"#).count(),
            2,
            "{query}: {body}"
        );
        assert!(
            body.contains(r#"data-more-show="Show all 12""#),
            "{query}: {body}"
        );
    }

    let refs = body_string(h.get_targeting("/repos/1", "refs-table").await).await;
    assert!(
        refs.starts_with(r#"<table id="refs-table" class="wp-num-table" data-more="10">"#),
        "{refs}"
    );
    assert!(!refs.contains("wp-split"), "{refs}");
}

/// A repo with no observed views has no first day to name, so the note
/// leaves the date out rather than inventing one.
#[tokio::test]
async fn the_traffic_note_drops_its_date_when_nothing_was_observed() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_referrer(ID_A, days_ago(1), "google", 5, 4).await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(
        body.contains("All time, not affected by the period above."),
        "{body}"
    );
}

/// The bar class is server markup, so a sort fragment carries it too and
/// nothing needs JavaScript to draw it.
#[tokio::test]
async fn share_bars_ride_in_the_sort_fragment() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_referrer(ID_A, days_ago(1), "big.example", 40, 9)
        .await;
    h.seed_referrer(ID_A, days_ago(1), "small.example", 10, 2)
        .await;

    let refs = body_string(
        h.get_targeting("/repos/1?rsort=referrer&rdir=asc", "refs-table")
            .await,
    )
    .await;
    assert!(
        refs.contains(r#"<td class="wp-bar-cell wp-share-20">big.example</td>"#),
        "{refs}"
    );
    assert!(
        refs.contains(r#"<td class="wp-bar-cell wp-share-5">small.example</td>"#),
        "{refs}"
    );
}

/// The repo page's disclosures and switcher are half server markup, half
/// app.js. With the client half renamed or gone the page still renders every
/// row, nothing collapses and nothing fails, so the client half is pinned
/// here, fetched as a browser gets it.
#[tokio::test]
async fn the_repo_page_client_hooks_ship_in_the_assets() {
    let h = harness();
    let js = body_string(h.get("/assets/app.js").await).await;
    for name in [
        // Row disclosure (a long traffic table collapses past its tenth
        // row): the class toggle, the boot and settle pass, and the two
        // selectors the delegated click reads.
        "function setMore(",
        "function initMore(",
        "[data-more-toggle]",
        "table[data-more]",
        // Events disclosure (the events list collapses its older rows): a
        // chip press opens the whole list first, so a filtered view is never
        // partial, and a jump to an older row opens the table holding it.
        "function showAllEvents(",
        "showAllEvents();",
        "function revealRow(",
        // The chart's event click calls it (the semicolon matches the call
        // in `focusRow`, not the declaration).
        "revealRow(row);",
        // Repo switcher (the header's "Switch repository" dropdown): an
        // outside click and Escape close the open dropdown, which Pico's
        // overlay does not always catch. The Escape needle is the
        // focus-return line, which only the switcher's keydown listener
        // contains; `evt.key !== "Escape"` alone already matches the toast's
        // handler and would pin nothing.
        "function closeMenus(",
        "details.dropdown[open]",
        "var hadFocus = menu.contains(document.activeElement);",
    ] {
        assert!(js.contains(name), "app.js is missing {name}");
    }
    let css = body_string(h.get("/assets/app.css").await).await;
    assert!(
        css.contains(".wp-collapsed .wp-more-row {\n  display: none;\n}"),
        "app.css no longer hides the rows past the cut"
    );
}

/// On a phone the kind cell is the event row's flexible track between the
/// date and the actions. A chip never wraps, so a long kind, which may run to
/// forty characters, ran under the Edit button; inside that grid it stops at
/// its cell's edge with an ellipsis.
#[tokio::test]
async fn a_long_kind_chip_stops_at_its_cell_on_a_phone() {
    let h = harness();
    let css = body_string(h.get("/assets/app.css").await).await;
    let phone = css
        .split_once("@media (max-width: 40rem) {\n  table.wp-events,")
        .unwrap_or_else(|| panic!("no phone events grid in app.css"))
        .1;
    let rule = phone
        .split_once("table.wp-events > tbody > tr > td:nth-child(2) > .wp-chip {")
        .unwrap_or_else(|| panic!("no phone kind-chip rule in the events grid"))
        .1
        .split('}')
        .next()
        .unwrap();
    for needle in [
        "max-width: 100%;",
        "overflow: hidden;",
        "text-overflow: ellipsis;",
    ] {
        assert!(rule.contains(needle), "{needle} missing from {rule}");
    }
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

/// Where you are and where to go next: the section in the nav, a crumb up,
/// every tracked repo one click away, the neighbours by name, and the repo
/// itself on GitHub.
#[tokio::test]
async fn the_header_places_the_repo_and_links_onward() {
    let h = harness();
    h.seed_repo(1, "octo/aaa").await;
    h.seed_repo(2, "octo/bbb").await;
    h.seed_repo(3, "octo/ccc").await;

    let first = body_string(h.get("/repos/1").await).await;
    assert!(
        first.contains(r#"<a href="/repos" aria-current="true">Repositories</a>"#),
        "{first}"
    );
    assert!(
        first.contains(concat!(
            r#"<nav class="wp-crumb" aria-label="Breadcrumb">"#,
            r#"<a href="/repos" data-period-link>Repositories</a>"#
        )),
        "{first}"
    );
    assert!(
        first.contains(
            r#"<details class="dropdown wp-switch"><summary>Switch repository</summary>"#
        ),
        "{first}"
    );
    assert!(
        first.contains(
            r#"<a href="/repos/1" data-period-link aria-current="page">octo/<wbr>aaa</a>"#
        ),
        "{first}"
    );
    assert!(
        first.contains(r#"<a href="/repos/3" data-period-link>octo/<wbr>ccc</a>"#),
        "{first}"
    );
    assert!(!first.contains(r#"rel="prev""#), "{first}");
    assert!(
        first.contains(concat!(
            r#"<a href="/repos/2" data-period-link rel="next">Next"#,
            r#"<span class="wp-visually-hidden">: octo/bbb</span>"#
        )),
        "{first}"
    );
    assert!(
        first.contains(r#"<a href="http://127.0.0.1:1/octo/aaa" rel="noopener noreferrer" class="wp-small">GitHub"#),
        "{first}"
    );
    assert!(
        first.contains(r#"Export <a href="/repos/1/export.csv" download>CSV</a>"#),
        "{first}"
    );

    let last = body_string(h.get("/repos/3").await).await;
    assert!(
        last.contains(r#"<a href="/repos/2" data-period-link rel="prev">"#),
        "{last}"
    );
    assert!(!last.contains(r#"rel="next""#), "{last}");
}

#[tokio::test]
async fn a_lone_repo_has_no_switcher() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(!body.contains("wp-repo-nav"), "{body}");
    // The crumb does not depend on having neighbours.
    assert!(body.contains(r#"class="wp-crumb""#), "{body}");
}

#[tokio::test]
async fn a_hostile_repo_name_is_escaped_in_the_switcher() {
    let h = harness();
    h.seed_repo(1, "octo/aaa").await;
    h.seed_repo(2, "octo/<b>x</b>").await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(!body.contains("<b>x</b>"), "{body}");
    assert!(
        body.contains("octo/<wbr>&lt;b&gt;x&lt;/<wbr>b&gt;"),
        "{body}"
    );
}

/// A failed last sync shows where the reader is already looking: beside
/// the name.
#[tokio::test]
async fn a_failed_sync_marks_the_title() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.state
        .db
        .call(|c| {
            c.execute(
                "UPDATE repos SET last_error = 'GitHub answered 502' WHERE id = 1",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let body = body_string(h.get("/repos/1").await).await;
    assert!(
        body.contains(r#"<h1>octo/<wbr>aaa <span class="wp-title-glyph"><span class="wp-danger""#),
        "{body}"
    );
    assert!(
        body.contains(r#"aria-label="Last sync failed: GitHub answered 502""#),
        "{body}"
    );
}

// ---------------------------------------------------------------------------
// Events + errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn events_data_island_carries_the_markers() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_event(
        ID_A,
        days_ago(2),
        "Show HN: watchpost",
        Some("hn"),
        "https://news.ycombinator.com/item?id=1",
    )
    .await;

    let body = body_string(h.get("/repos/1").await).await;
    let markers = island(&body, "events-data");
    let markers = markers.as_array().expect("markers must be an array");

    assert_eq!(markers.len(), 1, "markers were {markers:?}");
    assert_eq!(markers[0]["date"], json!(days_ago(2)));
    assert_eq!(markers[0]["kind"], json!("hn"));
    assert_eq!(markers[0]["title"], json!("Show HN: watchpost"));
    assert!(markers[0]["id"].is_i64(), "markers were {markers:?}");

    // The read-only table renders the event with its kind badge.
    assert!(body.contains("Show HN: watchpost"), "body was {body}");
    assert!(body.contains("wp-kind-"), "kind badge missing: {body}");
}

/// A release needs nothing from the user: it is a marker, a row and a chip.
#[tokio::test]
async fn a_github_release_is_marked_without_an_event_being_typed() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    let url = "https://github.com/octo/aaa/releases/tag/v1.0.0";
    let release = Release {
        id: 77,
        tag: "v1.0.0".into(),
        name: Some("First <stable>".into()),
        url: Some(url.into()),
        date: days_ago(2),
        prerelease: false,
    };
    h.state
        .db
        .call(move |c| queries::replace_releases(c, ID_A, &[release]))
        .await
        .unwrap();

    let body = body_string(h.get("/repos/1").await).await;
    assert_eq!(
        island(&body, "events-data"),
        json!([{"id": 77, "date": days_ago(2), "kind": "release",
                "title": "v1.0.0: First <stable>", "release": true}])
    );
    assert!(
        body.contains(r#"<tr id="release-row-77" data-kind="release">"#),
        "{body}"
    );
    assert!(
        body.contains(&format!(
            r#"<a href="{url}" rel="noopener noreferrer">v1.0.0: First &lt;stable&gt;</a>"#
        )),
        "{body}"
    );
    // The chip the filter mutes it with.
    assert!(body.contains(r#"data-chip-kind="release""#), "{body}");
}

#[tokio::test]
async fn unknown_repo_is_not_found() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;

    let resp = h.get("/repos/999").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // A styled page, not the bare string a `Display` impl would produce.
    let body = body_string(resp).await;
    assert!(body.starts_with("<!DOCTYPE html>"), "body was {body}");
    assert!(
        body.contains("That page or item does not exist."),
        "body was {body}"
    );
    assert!(
        body.contains(r#"<a href="/repos">Back to repos</a>"#),
        "no way back: {body}"
    );
}

/// `/repos/abc` names nothing, exactly as `/repos/999` does, so it gets the
/// same styled page instead of axum's text/plain 400 with a type name in it.
#[tokio::test]
async fn a_malformed_repo_id_is_the_styled_not_found_page() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;

    for uri in ["/repos/abc", "/repos/1.5", "/repos/%20"] {
        let resp = h.get(uri).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        let body = body_string(resp).await;
        assert!(body.starts_with("<!DOCTYPE html>"), "{uri}: {body}");
        assert!(
            body.contains("That page or item does not exist."),
            "{uri}: {body}"
        );
        assert!(!body.contains("i64"), "{uri}: {body}");
        assert!(!body.contains("Cannot parse"), "{uri}: {body}");
    }
}

#[tokio::test]
async fn markup_escapes_repo_and_referrer_names() {
    let h = harness();
    h.seed_repo(ID_A, "octo/<script>alert(1)</script>").await;
    h.seed_referrer(ID_A, days_ago(1), "</script><img src=x>", 3, 1)
        .await;

    let body = body_string(h.get("/repos/1").await).await;
    assert!(!body.contains("<script>alert(1)"), "body was {body}");
    assert!(!body.contains("<img src=x>"), "body was {body}");
    assert!(body.contains("&lt;script&gt;"), "body was {body}");
}

/// Junk in `days` already falls back, but a repeated key fails the extractor
/// itself, whose own answer is a text/plain 400.
#[tokio::test]
async fn a_repeated_query_key_falls_back_to_the_default() {
    let h = harness();
    h.seed_repo(ID_A, REPO_A).await;
    h.seed_stars(ID_A, days_ago(0), 3).await;

    let resp = h.get("/repos/1?days=7&days=30").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let payload = island(&body_string(resp).await, "chart-data");
    assert_eq!(payload["days"], json!(-1));
}
