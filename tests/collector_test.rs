//! Wiremock + in-memory-sqlite proofs for the collector cycle. The point of
//! these tests is isolation: one broken repo (or one broken endpoint) must
//! never cost the others their data, and a rate limit must stop the whole
//! cycle rather than burning the remaining budget.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use rusqlite::types::FromSql;
use serde_json::{Value, json};
use url::Url;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use chrono_tz::Tz;
use watchpost::collector::{CycleReport, backfill_stars_with_budget, run_cycle, try_run_cycle};
use watchpost::config::{Config, TokenSource};
use watchpost::db::{Db, queries};
use watchpost::gh_client::GhClient;
use watchpost::routes::setup::apply_token;
use watchpost::state::{AppState, CycleAbort, SyncStatus};
use watchpost::types::{AssetSnapshot, GhRepo, PopularKind};

const REPO_A: &str = "octo/aaa";
const REPO_B: &str = "octo/bbb";
const REPO_C: &str = "octo/ccc";
const ID_A: i64 = 1;
const ID_B: i64 = 2;
const ID_C: i64 = 3;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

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

fn state_for(server: &MockServer) -> Arc<AppState> {
    let base: Url = server.uri().parse().unwrap();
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
    Arc::new(AppState::new(
        Db::open_in_memory().unwrap(),
        cfg,
        Some(GhClient::new("t", base).unwrap()),
        Some("t"),
        TokenSource::Env,
    ))
}

/// The same harness with no token, for the install that has not been set up.
fn state_without_a_token() -> Arc<AppState> {
    let base: Url = "http://127.0.0.1:1/".parse().unwrap();
    let cfg = Config {
        github_token: None,
        cron_schedule: None,
        db_path: PathBuf::from(":memory:"),
        host: "127.0.0.1".into(),
        port: 8080,
        log_level: "info".into(),
        github_api_base: base.clone(),
        github_page_base: Some(base),
        timezone: Tz::UTC,
    };
    Arc::new(AppState::new(
        Db::open_in_memory().unwrap(),
        cfg,
        None,
        None,
        TokenSource::Unset,
    ))
}

async fn seed_tracked(state: &AppState, id: i64, name: &str) {
    let repo = gh_repo(id, name);
    state
        .db
        .call(move |c| {
            queries::upsert_repo(c, &repo)?;
            queries::set_tracked(c, id, true)
        })
        .await
        .unwrap();
}

/// Mount `/user/repos` returning exactly `repos` (single page).
async fn mount_discovery(server: &MockServer, repos: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(repos)))
        .mount(server)
        .await;
}

async fn mount_json(server: &MockServer, p: String, body: Value) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// Every per-repo endpoint answering 200 with recognisable values.
async fn mount_full_repo(server: &MockServer, id: i64, name: &str) {
    mount_json(server, format!("/repos/{name}"), repo_json(id, name)).await;
    mount_json(server, format!("/repos/{name}/pulls"), json!([{}, {}])).await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/views"),
        json!({"count": 5, "uniques": 3,
               "views": [{"timestamp": "2026-08-01T00:00:00Z", "count": 5, "uniques": 3}]}),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/clones"),
        json!({"count": 2, "uniques": 1,
               "clones": [{"timestamp": "2026-08-01T00:00:00Z", "count": 2, "uniques": 1}]}),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/popular/referrers"),
        json!([{"referrer": "google.com", "count": 10, "uniques": 4}]),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/traffic/popular/paths"),
        json!([{"path": "/octo/x", "title": "octo/x: t", "count": 7, "uniques": 3}]),
    )
    .await;
    mount_json(
        server,
        format!("/repos/{name}/releases"),
        json!([{"tag_name": "v1", "assets": [{"name": "app.bin", "download_count": 12,
                                               "created_at": "2026-07-30T10:00:00Z"}]}]),
    )
    .await;
}

/// One stargazer page (no `Link` header → the client reports `more == false`).
async fn mount_stargazers(server: &MockServer, name: &str, dates: &[&str]) {
    let body: Vec<Value> = dates.iter().map(|d| json!({"starred_at": d})).collect();
    mount_json(
        server,
        format!("/repos/{name}/stargazers"),
        Value::Array(body),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Assertion helpers
// ---------------------------------------------------------------------------

async fn scalar<T: FromSql + Send + 'static>(state: &AppState, sql: &'static str) -> T {
    state
        .db
        .call(move |c| c.query_row(sql, [], |r| r.get(0)).map_err(Into::into))
        .await
        .unwrap()
}

async fn repo_field<T: FromSql + Send + 'static>(state: &AppState, id: i64, col: &str) -> T {
    let sql = format!("SELECT {col} FROM repos WHERE id = {id}");
    state
        .db
        .call(move |c| c.query_row(&sql, [], |r| r.get(0)).map_err(Into::into))
        .await
        .unwrap()
}

/// Make the next write of `table` fail, the way a constraint, a disk error or
/// a schema drift would: the statement aborts partway through the batch around
/// it. `when` is a SQL predicate over `NEW`.
async fn fail_writes_to(state: &AppState, table: &str, when: &str) {
    let sql = format!(
        "CREATE TRIGGER fail_{table} BEFORE INSERT ON {table} WHEN {when}
         BEGIN SELECT RAISE(ABORT, 'injected write failure'); END"
    );
    state
        .db
        .call(move |c| c.execute_batch(&sql).map_err(Into::into))
        .await
        .unwrap();
}

/// Ids the picker/dashboard would show, in `known_repos` order (by name).
async fn known_repo_ids(state: &AppState) -> Vec<i64> {
    state
        .db
        .call(|c| queries::known_repos(c))
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect()
}

async fn count(state: &AppState, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    state
        .db
        .call(move |c| c.query_row(&sql, [], |r| r.get(0)).map_err(Into::into))
        .await
        .unwrap()
}

async fn stars_on(state: &AppState, id: i64, date: &str) -> Option<i64> {
    let sql = format!("SELECT stars FROM repo_stats WHERE repo_id = {id} AND date = '{date}'");
    state
        .db
        .call(move |c| {
            c.query_row(&sql, [], |r| r.get(0))
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
                .map_err(Into::into)
        })
        .await
        .unwrap()
}

/// `(stars, forks, watchers, issues, prs)` as stored for one day.
type Counters = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn today() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn happy_path_populates_all_tables() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    mount_stargazers(
        &server,
        REPO_A,
        &["2026-01-01T10:00:00Z", "2026-01-02T09:00:00Z"],
    )
    .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;
    assert_eq!(report.repos_ok, 1);
    assert_eq!(report.repos_failed, 0);
    assert_eq!(report.aborted, None);

    // Point-in-time snapshot from the per-repo meta call.
    let d = today();
    let row: Counters = state
        .db
        .call(move |c| {
            c.query_row(
                "SELECT stars, forks, watchers, issues, prs FROM repo_stats
                 WHERE repo_id = 1 AND date = ?1",
                [d],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    // issues = open_issues_count (5) - open PRs (2)
    assert_eq!(row, (Some(10), Some(4), Some(3), Some(3), Some(2)));

    // Traffic lands on GitHub's own dates, not today.
    let views: (i64, i64) = state
        .db
        .call(|c| {
            c.query_row(
                "SELECT views_count, views_uniques FROM repo_stats
                 WHERE repo_id = 1 AND date = '2026-08-01'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(views, (5, 3));
    let clones: (i64, i64) = state
        .db
        .call(|c| {
            c.query_row(
                "SELECT clones_count, clones_uniques FROM repo_stats
                 WHERE repo_id = 1 AND date = '2026-08-01'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(clones, (2, 1));

    assert_eq!(
        scalar::<String>(&state, "SELECT referrer FROM repo_referrers").await,
        "google.com"
    );
    assert_eq!(
        scalar::<String>(&state, "SELECT path FROM repo_popular_paths").await,
        "/octo/x"
    );
    assert_eq!(
        scalar::<i64>(&state, "SELECT download_count FROM release_assets").await,
        12
    );
    assert_eq!(
        scalar::<String>(&state, "SELECT release_tag FROM release_assets").await,
        "v1"
    );
    assert_eq!(
        scalar::<String>(&state, "SELECT created_at FROM release_assets").await,
        "2026-07-30T10:00:00Z"
    );

    // Star backfill: cumulative counts per day, then marked done.
    assert_eq!(stars_on(&state, ID_A, "2026-01-01").await, Some(1));
    assert_eq!(stars_on(&state, ID_A, "2026-01-02").await, Some(2));
    assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 1);
    assert!(
        repo_field::<Option<String>>(&state, ID_A, "last_synced_at")
            .await
            .is_some()
    );
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_A, "last_error").await,
        None
    );
}

#[tokio::test]
async fn repo_404_does_not_block_next_repo() {
    let server = MockServer::start().await;
    // A is discovered but every one of its endpoints 404s (unmounted).
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_full_repo(&server, ID_B, REPO_B).await;
    mount_stargazers(&server, REPO_B, &["2026-01-01T10:00:00Z"]).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.repos_failed, 1);
    assert_eq!(report.repos_ok, 1);
    assert_eq!(report.aborted, None);

    // B got its data despite A being broken.
    assert!(stars_on(&state, ID_B, &today()).await.is_some());

    // A carries the failure bookkeeping.
    // Stored for the UI, so it names the category and not the API URL that
    // produced it.
    let err = repo_field::<Option<String>>(&state, ID_A, "last_error")
        .await
        .expect("A should have recorded an error");
    assert!(err.contains("no access"), "got {err}");
    assert!(!err.contains("http"), "api url leaked: {err}");
    assert!(!err.contains(REPO_A), "repo path leaked: {err}");
    assert_eq!(repo_field::<i64>(&state, ID_A, "error_streak").await, 1);
    let backoff = repo_field::<Option<String>>(&state, ID_A, "backoff_until")
        .await
        .expect("A should be backed off");
    let until = chrono::DateTime::parse_from_rfc3339(&backoff).unwrap();
    assert!(until > Utc::now(), "backoff must be in the future");
    assert_eq!(stars_on(&state, ID_A, &today()).await, None);
}

#[tokio::test]
async fn secondary_limit_aborts_cycle_and_sets_gate() {
    let server = MockServer::start().await;
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_json(&server, format!("/repos/{REPO_A}"), repo_json(ID_A, REPO_A)).await;
    // Always limited: the client's single internal retry is exhausted too.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/traffic/views")))
        .respond_with(ResponseTemplate::new(403).insert_header("retry-after", "1"))
        .expect(2)
        .mount(&server)
        .await;
    // B must never be touched once the gate closes.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_B}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(repo_json(ID_B, REPO_B)))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_B}/stargazers")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(0)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    let report = run_cycle(state.clone()).await;

    assert!(report.aborted.is_some(), "cycle must report an abort");
    assert!(state.gate.blocked_until().is_some(), "gate must be set");
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_B, "last_synced_at").await,
        None
    );
    assert_eq!(repo_field::<i64>(&state, ID_B, "stars_synced").await, 0);
    server.verify().await;
}

#[tokio::test]
async fn partial_failure_lands_partial_data() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_json(&server, format!("/repos/{REPO_A}"), repo_json(ID_A, REPO_A)).await;
    mount_json(&server, format!("/repos/{REPO_A}/pulls"), json!([{}, {}])).await;
    mount_json(
        &server,
        format!("/repos/{REPO_A}/traffic/views"),
        json!({"count": 5, "uniques": 3,
               "views": [{"timestamp": "2026-08-01T00:00:00Z", "count": 5, "uniques": 3}]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/releases")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;
    assert_eq!(report.aborted, None);

    // Meta + views landed …
    assert_eq!(stars_on(&state, ID_A, &today()).await, Some(10));
    let views: i64 = scalar(
        &state,
        "SELECT views_count FROM repo_stats WHERE repo_id = 1 AND date = '2026-08-01'",
    )
    .await;
    assert_eq!(views, 5);
    // … releases did not.
    assert_eq!(count(&state, "release_assets").await, 0);

    let err = repo_field::<Option<String>>(&state, ID_A, "last_error")
        .await
        .expect("partial sync must record an error");
    assert!(err.contains("partial"), "got {err}");
    // The failing endpoint's label survives; the URL behind it does not.
    assert!(err.contains("releases"), "got {err}");
    assert!(err.contains("(500)"), "got {err}");
    assert!(!err.contains("http"), "api url leaked: {err}");
    // A partial failure must not lock the repo out of the next cycle.
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_A, "backoff_until").await,
        None
    );
}

/// A partial sync counts as a sync, not as a strike: it records a timestamp,
/// leaves the streak alone and stays out of backoff. If it counted, a repo with
/// one permanently broken endpoint would arrive at its first real failure with
/// a streak deep enough to back off for a day instead of 30 minutes.
#[tokio::test]
async fn partial_sync_does_not_inflate_the_backoff_streak() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    // First cycle only: meta and pulls answer, releases 500 → partial sync.
    // Everything is unmounted by the second cycle, so that one 404s throughout
    // and is a total failure.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(repo_json(ID_A, REPO_A)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{}])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/releases")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    run_cycle(state.clone()).await;

    assert_eq!(
        repo_field::<i64>(&state, ID_A, "error_streak").await,
        0,
        "a partial sync must not count as a strike"
    );
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_A, "backoff_until").await,
        None
    );
    assert!(
        repo_field::<Option<String>>(&state, ID_A, "last_synced_at")
            .await
            .is_some(),
        "data landed, so the repo counts as synced"
    );

    // Now the repo fails outright: this is the first strike, so the backoff is
    // the first step (30 minutes), not a later one.
    run_cycle(state.clone()).await;

    assert_eq!(repo_field::<i64>(&state, ID_A, "error_streak").await, 1);
    let backoff = repo_field::<Option<String>>(&state, ID_A, "backoff_until")
        .await
        .expect("a total failure must back the repo off");
    let until = chrono::DateTime::parse_from_rfc3339(&backoff)
        .unwrap()
        .with_timezone(&Utc);
    assert!(until > Utc::now(), "backoff must be in the future");
    assert!(
        until < Utc::now() + chrono::Duration::minutes(45),
        "first failure must back off ~30min, got {backoff}"
    );
}

/// The per-repo write batch is one transaction: an endpoint that answered is
/// only stored if all of them are. Otherwise a repo could end a cycle holding
/// today's traffic with yesterday's counters beside it.
#[tokio::test]
async fn a_failed_write_lands_none_of_the_repo_batch() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    // Release assets are written last, so everything else in the batch has
    // already been written by the time this aborts.
    fail_writes_to(&state, "release_assets", "1").await;

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.repos_failed, 1);
    assert_eq!(report.repos_ok, 0);
    assert_eq!(count(&state, "release_assets").await, 0);
    assert_eq!(count(&state, "repo_referrers").await, 0, "referrers landed");
    assert_eq!(count(&state, "repo_popular_paths").await, 0, "paths landed");
    assert_eq!(
        count(&state, "repo_stats").await,
        0,
        "stats and traffic landed without the rest of the batch"
    );
}

/// Same rule for the discovery batch: a listing is written whole or not at all.
#[tokio::test]
async fn a_failed_discovery_write_lands_no_repos() {
    let server = MockServer::start().await;
    // A is written first and B fails, so A is what proves the rollback.
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;

    let state = state_for(&server);
    fail_writes_to(&state, "repos", &format!("NEW.name = '{REPO_B}'")).await;

    run_cycle(state.clone()).await;

    assert_eq!(
        count(&state, "repos").await,
        0,
        "a half-written listing must roll back"
    );
}

/// Every day-keyed number stored for `repo_id`, printed for comparison.
async fn stored_values(state: &AppState, repo_id: i64) -> String {
    state
        .db
        .call(move |c| {
            Ok(format!(
                "{:#?}",
                (
                    queries::export_stats(c, repo_id)?,
                    queries::export_popular(c, repo_id, PopularKind::Referrers)?,
                    queries::export_popular(c, repo_id, PopularKind::Paths)?,
                    queries::export_release_assets(c, repo_id)?,
                )
            ))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn run_cycle_twice_identical_rowcounts() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    mount_stargazers(
        &server,
        REPO_A,
        &["2026-01-01T10:00:00Z", "2026-01-02T09:00:00Z"],
    )
    .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    run_cycle(state.clone()).await;
    let after_one = (
        count(&state, "repos").await,
        count(&state, "repo_stats").await,
        count(&state, "repo_referrers").await,
        count(&state, "repo_popular_paths").await,
        count(&state, "release_assets").await,
    );
    let values_one = stored_values(&state, ID_A).await;

    run_cycle(state.clone()).await;
    let after_two = (
        count(&state, "repos").await,
        count(&state, "repo_stats").await,
        count(&state, "repo_referrers").await,
        count(&state, "repo_popular_paths").await,
        count(&state, "release_assets").await,
    );

    assert_eq!(after_one, after_two, "second cycle must not duplicate rows");
    assert!(after_one.4 > 0, "first cycle must have written something");
    // An upsert that added to the day instead of rewriting it would keep the
    // row counts above and double every number.
    assert_eq!(
        values_one,
        stored_values(&state, ID_A).await,
        "second cycle must not change what the day holds"
    );
}

#[tokio::test]
async fn an_asset_renamed_between_two_syncs_leaves_one_row_for_the_day() {
    // GitHub keeps an asset's count across a rename, so a day holding the
    // asset under both names would count the same downloads twice.
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    let releases = |name: &str| {
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO_A}/releases")))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!([{"tag_name": "v1", "assets": [{"name": name, "download_count": 16}]}]),
            ))
            .with_priority(1)
    };

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    // Equal priority, so the first mounted answers until it runs out.
    releases("app-release.apk")
        .up_to_n_times(1)
        .mount(&server)
        .await;
    releases("app-1.0.0.apk").mount(&server).await;
    run_cycle(state.clone()).await;
    run_cycle(state.clone()).await;

    assert_eq!(count(&state, "release_assets").await, 1);
    assert_eq!(
        scalar::<String>(&state, "SELECT asset_name FROM release_assets").await,
        "app-1.0.0.apk"
    );
    assert_eq!(downloads_total(&state).await, Some(16));
}

/// GitHub answering "no releases" is a reading. A repo whose last release was
/// deleted since yesterday holds no downloads today, however often it is read.
#[tokio::test]
async fn an_empty_release_list_is_recorded_as_read() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/releases")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(1)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_yesterdays_asset(&state).await;
    run_cycle(state.clone()).await;
    run_cycle(state.clone()).await;

    // Yesterday's and today's, once each.
    assert_eq!(count(&state, "release_readings").await, 2);
    assert_eq!(downloads_total(&state).await, Some(0));
}

/// A release list GitHub did not answer with is not a reading: the total stays
/// at its last known level.
#[tokio::test]
async fn a_failed_release_read_is_not_recorded_as_an_empty_one() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/releases")))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_yesterdays_asset(&state).await;
    run_cycle(state.clone()).await;

    assert_eq!(count(&state, "release_readings").await, 1);
    assert_eq!(downloads_total(&state).await, Some(500));
}

async fn seed_yesterdays_asset(state: &AppState) {
    let yesterday = (Utc::now().date_naive() - chrono::Duration::days(1)).to_string();
    state
        .db
        .call(move |c| {
            queries::upsert_release_assets(
                c,
                ID_A,
                &yesterday,
                &[AssetSnapshot {
                    release_tag: "v1".into(),
                    asset_name: "app.bin".into(),
                    download_count: 500,
                    created_at: None,
                }],
            )
        })
        .await
        .unwrap();
}

async fn downloads_total(state: &AppState) -> Option<i64> {
    state
        .db
        .call(|c| queries::latest_downloads_total(c, ID_A))
        .await
        .unwrap()
}

/// `(date, title, kind, url)` of each timeline entry, newest first.
async fn timeline(state: &AppState) -> Vec<(String, String, String, Option<String>)> {
    state
        .db
        .call(|c| queries::timeline(c, ID_A))
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.date, e.title, e.kind.unwrap_or_default(), e.url))
        .collect()
}

#[tokio::test]
async fn published_releases_join_the_timeline_and_drafts_do_not() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    let page = |tag: &str| format!("https://github.com/{REPO_A}/releases/tag/{tag}");
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/releases")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 4, "tag_name": "v3", "name": null, "draft": true, "prerelease": false,
             "published_at": null, "html_url": page("untagged-1"), "assets": []},
            // Published just before midnight UTC. No assets, so nothing in
            // `release_assets` knows about it.
            {"id": 3, "tag_name": "v2", "name": "Big rewrite", "draft": false,
             "prerelease": false, "published_at": "2026-08-02T23:59:59Z",
             "html_url": page("v2"), "assets": []},
            {"id": 2, "tag_name": "v2-rc1", "name": "", "draft": false, "prerelease": true,
             "published_at": "2026-08-01T09:00:00Z", "html_url": page("v2-rc1"), "assets": []},
            // The link reaches an `href`, so it gets the check a typed one does.
            {"id": 1, "tag_name": "v1", "name": "v1", "draft": false, "prerelease": false,
             "published_at": "2026-07-30T09:00:00Z", "html_url": "javascript:alert(1)",
             "assets": [{"name": "app.bin", "download_count": 12}]},
        ])))
        .with_priority(1)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    run_cycle(state.clone()).await;
    // A second read of the same list adds nothing.
    run_cycle(state.clone()).await;

    let entry = |date: &str, title: &str, kind: &str, url: Option<String>| {
        (date.to_owned(), title.to_owned(), kind.to_owned(), url)
    };
    assert_eq!(
        timeline(&state).await,
        [
            entry("2026-08-02", "v2: Big rewrite", "release", Some(page("v2"))),
            entry("2026-08-01", "v2-rc1", "pre-release", Some(page("v2-rc1"))),
            entry("2026-07-30", "v1", "release", None),
        ]
    );
    // Worked out on read: nothing was written among the user's own events.
    assert_eq!(count(&state, "events").await, 0);
}

#[tokio::test]
async fn a_release_deleted_on_github_leaves_and_a_failed_read_removes_nothing() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    let release = |id: i64, tag: &str| json!({"id": id, "tag_name": tag, "published_at": "2026-08-01T09:00:00Z", "assets": []});
    let once = |status: u16, body: Value| {
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO_A}/releases")))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .with_priority(1)
            .up_to_n_times(1)
    };

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    // Equal priority, so each answers one read in the order mounted.
    let both = json!([release(2, "v2"), release(1, "v1")]);
    once(200, both).mount(&server).await;
    once(403, json!({})).mount(&server).await;
    once(200, json!([release(2, "v2")])).mount(&server).await;
    once(200, json!([])).mount(&server).await;

    for expected in [2, 2, 1, 0] {
        run_cycle(state.clone()).await;
        assert_eq!(count(&state, "releases").await, expected);
    }
}

#[tokio::test]
async fn discovery_failure_falls_back_to_per_repo() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount_full_repo(&server, ID_A, REPO_A).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.repos_ok, 1);
    assert_eq!(report.aborted, None);
    assert_eq!(stars_on(&state, ID_A, &today()).await, Some(10));
    assert_eq!(repo_field::<i64>(&state, ID_A, "hidden").await, 0);
}

#[tokio::test]
async fn discovery_failure_never_hides() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    // B is tracked but completely absent upstream — still must not be hidden
    // when discovery itself failed.

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    run_cycle(state.clone()).await;

    assert_eq!(count(&state, "repos WHERE hidden = 1").await, 0);
    assert_eq!(stars_on(&state, ID_A, &today()).await, Some(10));
}

#[tokio::test]
async fn vanished_repo_marked_hidden_on_successful_discovery() {
    let server = MockServer::start().await;
    // Discovery no longer lists B.
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;
    // Pre-existing history for B that must survive hiding.
    state
        .db
        .call(|c| queries::insert_star_history(c, ID_B, &[("2026-01-01".to_string(), 42)]))
        .await
        .unwrap();

    run_cycle(state.clone()).await;

    assert_eq!(repo_field::<i64>(&state, ID_B, "hidden").await, 1);
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_B, "last_synced_at").await,
        None,
        "hidden repo must not be synced"
    );
    assert_eq!(stars_on(&state, ID_B, "2026-01-01").await, Some(42));
    assert_eq!(repo_field::<i64>(&state, ID_A, "hidden").await, 0);
}

#[tokio::test]
async fn rediscovered_repo_is_unhidden() {
    let server = MockServer::start().await;
    // B was hidden by an earlier truncated listing; this listing has it again.
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    mount_full_repo(&server, ID_B, REPO_B).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;
    state
        .db
        .call(|c| queries::mark_hidden(c, &[ID_B]))
        .await
        .unwrap();
    assert_eq!(known_repo_ids(&state).await, vec![ID_A]);

    run_cycle(state.clone()).await;

    assert_eq!(repo_field::<i64>(&state, ID_B, "hidden").await, 0);
    assert_eq!(known_repo_ids(&state).await, vec![ID_A, ID_B]);
    // Back in the cycle too, not just visible.
    assert_eq!(stars_on(&state, ID_B, &today()).await, Some(10));
}

/// A deleted repo nobody tracks used to stay in the picker for good, because
/// only the tracked ones were compared with the listing.
#[tokio::test]
async fn an_untracked_repo_leaves_the_picker_with_its_listing_and_returns_with_it() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([repo_json(ID_A, REPO_A)])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    let untracked = gh_repo(ID_B, REPO_B);
    state
        .db
        .call(move |c| queries::upsert_repo(c, &untracked))
        .await
        .unwrap();
    assert_eq!(known_repo_ids(&state).await, vec![ID_A, ID_B]);

    run_cycle(state.clone()).await;
    assert_eq!(known_repo_ids(&state).await, vec![ID_A]);

    run_cycle(state.clone()).await;
    assert_eq!(known_repo_ids(&state).await, vec![ID_A, ID_B]);
    assert_eq!(repo_field::<i64>(&state, ID_B, "tracked").await, 0);
}

#[tokio::test]
async fn empty_discovery_never_hides() {
    let server = MockServer::start().await;
    // A rotated PAT without repo scope answers 200 [] — that must never be
    // read as "every tracked repo vanished".
    mount_discovery(&server, vec![]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    run_cycle(state.clone()).await;

    assert_eq!(count(&state, "repos WHERE hidden = 1").await, 0);
    // The cycle itself still ran.
    assert_eq!(stars_on(&state, ID_A, &today()).await, Some(10));
}

#[tokio::test]
async fn discovery_missing_all_tracked_never_hides() {
    let server = MockServer::start().await;
    // Discovery answers with repos, but none of the tracked ones — a stripped
    // Link header truncating pagination looks exactly like this. Hiding every
    // tracked repo at once is never trusted.
    mount_discovery(&server, vec![repo_json(ID_C, REPO_C)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    run_cycle(state.clone()).await;

    assert_eq!(count(&state, "repos WHERE hidden = 1").await, 0);
    assert_eq!(repo_field::<i64>(&state, ID_A, "hidden").await, 0);
    assert_eq!(repo_field::<i64>(&state, ID_B, "hidden").await, 0);
}

#[tokio::test]
async fn a_renamed_repo_whose_old_name_is_reused_keeps_syncing_under_its_new_name() {
    // A was renamed and a new repo B created under A's old name. GitHub sorts
    // the listing by name, so B arrives while A's row still holds that name.
    let renamed = "octo/aaa-old";
    let server = MockServer::start().await;
    mount_discovery(
        &server,
        vec![repo_json(ID_B, REPO_A), repo_json(ID_A, renamed)],
    )
    .await;
    mount_full_repo(&server, ID_B, REPO_A).await;
    mount_full_repo(&server, ID_A, renamed).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;

    assert_eq!((report.repos_ok, report.repos_failed), (1, 0));
    assert_eq!(repo_field::<String>(&state, ID_A, "name").await, renamed);
    assert_eq!(stars_on(&state, ID_A, &today()).await, Some(10));
    // The history stays with the id; the newcomer starts untracked.
    assert_eq!(repo_field::<String>(&state, ID_B, "name").await, REPO_A);
    assert_eq!(repo_field::<i64>(&state, ID_B, "tracked").await, 0);
}

#[tokio::test]
async fn a_sync_that_finds_another_repo_at_the_name_writes_nothing() {
    // Discovery failing leaves A's row on its old name, which GitHub now gives
    // to B. Every endpoint at that name answers for B, so none of it is A's.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount_full_repo(&server, ID_B, REPO_A).await;
    // The star backfill goes by name as well, later in the same cycle.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/stargazers")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"starred_at": "2026-01-01T10:00:00Z"}])),
        )
        .expect(0)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;

    assert_eq!((report.repos_ok, report.repos_failed), (0, 1));
    assert_eq!(count(&state, "repo_stats").await, 0);
    assert_eq!(count(&state, "repo_referrers").await, 0);
    assert_eq!(count(&state, "release_assets").await, 0);
    assert_eq!(count(&state, "repos").await, 1);
    let error: String = repo_field(&state, ID_A, "last_error").await;
    assert!(error.contains("another repository"), "{error}");
    assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 0);
    server.verify().await;
}

#[tokio::test]
async fn gate_blocked_skips_cycle() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(repo_json(ID_A, REPO_A)))
        .expect(0)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    state
        .gate
        .block_until(Utc::now() + chrono::Duration::hours(1));

    let report = run_cycle(state.clone()).await;

    assert!(report.aborted.is_some());
    assert_eq!(report.repos_ok, 0);
    assert_eq!(report.repos_failed, 0);
    server.verify().await;
}

/// `(error_streak, backoff_until, last_error)`: what a failure left on a repo.
async fn bookkeeping(state: &AppState, id: i64) -> (i64, Option<String>, Option<String>) {
    (
        repo_field(state, id, "error_streak").await,
        repo_field(state, id, "backoff_until").await,
        repo_field(state, id, "last_error").await,
    )
}

/// An expired token used to walk every repo's backoff up to a day, and pasting
/// a new one did not bring them back: Sync now skipped them all.
#[tokio::test]
async fn a_rejected_token_stops_the_cycle_and_a_new_one_syncs_at_once() {
    let server = MockServer::start().await;
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    // The token dies between the listing and the first repo.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}")))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_B}")))
        .respond_with(ResponseTemplate::new(401))
        .expect(0)
        .mount(&server)
        .await;
    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.aborted, Some(CycleAbort::TokenRejected));
    assert_eq!((report.repos_failed, report.repos_tracked), (0, 2));
    assert_eq!(state.gate.blocked_until(), None, "only a limit closes it");
    // Both repos say why they are behind, and neither is made to wait for it.
    for id in [ID_A, ID_B] {
        let (streak, backoff, error) = bookkeeping(&state, id).await;
        assert_eq!((streak, backoff), (0, None));
        let error = error.expect("the failed-sync line reads last_error");
        assert!(error.contains("rejected the token"), "{error}");
    }
    server.verify().await;

    let fresh = MockServer::start().await;
    mount_discovery(
        &fresh,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_full_repo(&fresh, ID_A, REPO_A).await;
    mount_full_repo(&fresh, ID_B, REPO_B).await;
    let gh = GhClient::new("t2", fresh.uri().parse().unwrap()).unwrap();
    state.install_token(gh, "t2", TokenSource::Database);

    let report = run_cycle(state.clone()).await;

    assert_eq!((report.repos_ok, report.repos_skipped), (2, 0));
    assert_eq!(bookkeeping(&state, ID_A).await, (0, None, None));
}

/// Run a cycle on an old token that is answered `status` at `held`, and save a
/// new token while that one request is in flight. The old token's server holds
/// the answer until the save is done, so nothing depends on timing.
///
/// Returns the state, the cycle's report, and the server the new token talks
/// to, on which both repos sync.
async fn save_a_token_during(
    held: String,
    status: u16,
) -> (Arc<AppState>, CycleReport, MockServer) {
    let repos = || vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)];
    let old = MockServer::start().await;
    let (reached, mut in_flight) = tokio::sync::mpsc::unbounded_channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    // Mounted first, so it wins over the good answers below.
    Mock::given(method("GET"))
        .and(path(held))
        .respond_with(move |_: &wiremock::Request| {
            let _ = reached.send(());
            let _ = released.lock().unwrap().recv();
            ResponseTemplate::new(status)
        })
        .mount(&old)
        .await;
    mount_discovery(&old, repos()).await;

    let fresh = MockServer::start().await;
    let core = json!({"limit": 5000, "remaining": 4999, "reset": 0});
    mount_json(
        &fresh,
        "/rate_limit".into(),
        json!({"resources": {"core": core}}),
    )
    .await;
    mount_discovery(&fresh, repos()).await;
    for server in [&old, &fresh] {
        mount_full_repo(server, ID_B, REPO_B).await;
    }
    mount_full_repo(&fresh, ID_A, REPO_A).await;

    let state = state_for(&fresh);
    let gh = GhClient::new("old", old.uri().parse().unwrap()).unwrap();
    state.install_token(gh, "old", TokenSource::Database);
    for (id, name) in [(ID_A, REPO_A), (ID_B, REPO_B)] {
        seed_tracked(&state, id, name).await;
        state
            .db
            .call(move |c| queries::record_sync_err(c, id, "an earlier failure", None))
            .await
            .unwrap();
    }

    let cycle = tokio::spawn(run_cycle(Arc::clone(&state)));
    in_flight.recv().await.unwrap();
    apply_token(&state, "new").await.unwrap();
    release.send(()).unwrap();
    drop(release);
    (state, cycle.await.unwrap(), fresh)
}

/// Saving a token ends every backoff. The cycle already running on the old one
/// used to put them straight back, or to report the new token as rejected.
#[tokio::test]
async fn a_token_saved_mid_cycle_is_not_charged_with_the_old_ones_failures() {
    for (held, status) in [
        // No access to the repo: this used to be a backoff.
        (format!("/repos/{REPO_A}"), 404),
        // The old token was revoked: this used to be "rejected the token".
        (format!("/repos/{REPO_A}"), 401),
        ("/user/repos".to_owned(), 401),
    ] {
        let case = format!("{status} at {held}");
        let (state, report, _fresh) = save_a_token_during(held, status).await;

        assert_eq!(report.aborted, Some(CycleAbort::TokenReplaced), "{case}");
        assert_eq!((report.repos_ok, report.repos_failed), (0, 0), "{case}");
        for id in [ID_A, ID_B] {
            assert_eq!(
                bookkeeping(&state, id).await,
                (0, None, Some("an earlier failure".to_owned())),
                "{case}"
            );
        }
        let status = watchpost::state::lock_recover(&state.sync).clone();
        assert!(
            matches!(&status, SyncStatus::Done { failed, .. } if failed.is_empty()),
            "{case}: {status:?}"
        );

        let report = run_cycle(state.clone()).await;

        assert_eq!((report.repos_ok, report.repos_skipped), (2, 0), "{case}");
        assert_eq!(bookkeeping(&state, ID_A).await, (0, None, None), "{case}");
    }
}

/// Hold the database connection until the returned sender is used or dropped, so
/// that everything else waits its turn behind it. `last` runs just before the
/// connection is given up.
async fn hold_the_database(
    state: &Arc<AppState>,
    last: impl FnOnce(&rusqlite::Connection, &AppState) + Send + 'static,
) -> std::sync::mpsc::Sender<()> {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (held, holding) = tokio::sync::oneshot::channel();
    let app = Arc::clone(state);
    tokio::spawn(async move {
        let db = Arc::clone(&app);
        db.db
            .call(move |c| {
                held.send(()).unwrap();
                let _ = released.recv();
                last(c, &app);
                Ok(())
            })
            .await
            .unwrap();
    });
    holding.await.unwrap();
    release
}

/// The narrowest window: the failure is known and only its write is waiting,
/// behind the very database call that saves the new token.
///
/// The pause lets the cycle reach that write. It cannot make this test fail: a
/// cycle that is slower still finds the new token.
#[tokio::test]
async fn a_token_saved_while_the_failure_waits_to_be_written_is_not_charged() {
    for status in [404, 401] {
        let old = MockServer::start().await;
        mount_discovery(&old, vec![repo_json(ID_A, REPO_A)]).await;
        let (reached, mut in_flight) = tokio::sync::mpsc::unbounded_channel();
        let (go_on, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO_A}")))
            .respond_with(move |_: &wiremock::Request| {
                let _ = reached.send(());
                let _ = held.lock().unwrap().recv();
                ResponseTemplate::new(status)
            })
            .mount(&old)
            .await;
        let state = state_for(&old);
        seed_tracked(&state, ID_A, REPO_A).await;

        let cycle = tokio::spawn(run_cycle(Arc::clone(&state)));
        in_flight.recv().await.unwrap();
        let base: Url = old.uri().parse().unwrap();
        let release = hold_the_database(&state, move |c, app| {
            queries::clear_backoff(c).unwrap();
            let gh = GhClient::new("new", base).unwrap();
            app.install_token(gh, "new", TokenSource::Database);
        })
        .await;
        drop(go_on);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(release);
        let report = cycle.await.unwrap();

        assert_eq!(report.aborted, Some(CycleAbort::TokenReplaced), "{status}");
        assert_eq!(report.repos_failed, 0, "{status}");
        assert_eq!(bookkeeping(&state, ID_A).await, (0, None, None), "{status}");
    }
}

/// The other half of the same guarantee: once the token is stored and the
/// backoffs are cleared, the client is already the new one. A gap between the
/// two is where a cycle on the old token could put a backoff back.
#[tokio::test]
async fn a_saved_token_is_in_use_the_moment_it_is_stored() {
    let server = MockServer::start().await;
    let core = json!({"limit": 5000, "remaining": 4999, "reset": 0});
    mount_json(
        &server,
        "/rate_limit".into(),
        json!({"resources": {"core": core}}),
    )
    .await;
    let state = state_for(&server);
    let gh = GhClient::new("old", server.uri().parse().unwrap()).unwrap();
    state.install_token(gh, "old", TokenSource::Database);
    let old = state.gh().unwrap();

    // The save gets as far as waiting for the database, and is then polled only
    // until its write has landed: what it does afterwards has not happened yet.
    let release = hold_the_database(&state, |_, _| {}).await;
    let mut save = Box::pin(apply_token(&state, "new"));
    let wait = std::time::Duration::from_millis(300);
    assert!(tokio::time::timeout(wait, &mut save).await.is_err());
    drop(release);
    let stored = |c: &mut rusqlite::Connection| queries::get_setting(c, queries::GITHUB_TOKEN_KEY);
    while state.db.call(stored).await.unwrap().is_none() {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(1), &mut save).await;
    }

    assert!(!Arc::ptr_eq(&old, &state.gh().unwrap()));
}

/// By the backfill the syncs are done, so the old token's end takes nothing away
/// from the cycle.
#[tokio::test]
async fn a_token_saved_during_the_star_backfill_is_not_reported_as_rejected() {
    let (state, report, _fresh) =
        save_a_token_during(format!("/repos/{REPO_B}/stargazers"), 401).await;

    assert_eq!(report.aborted, None);
    assert_eq!(bookkeeping(&state, ID_B).await, (0, None, None));
    assert_eq!(repo_field::<i64>(&state, ID_B, "stars_synced").await, 0);
}

#[tokio::test]
async fn a_token_rejected_at_discovery_costs_no_repo_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;
    // B is already waiting out a failure of its own, and keeps saying so.
    let until = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    state
        .db
        .call(move |c| queries::record_sync_err(c, ID_B, "its own failure", Some(&until)))
        .await
        .unwrap();

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.aborted, Some(CycleAbort::TokenRejected));
    assert_eq!(report.repos_tracked, 2);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let (streak, backoff, error) = bookkeeping(&state, ID_A).await;
    assert_eq!((streak, backoff), (0, None));
    assert!(error.unwrap().contains("rejected the token"));
    let (_, _, error) = bookkeeping(&state, ID_B).await;
    assert_eq!(error.as_deref(), Some("its own failure"));
}

/// An outage is over when the network is back, not hours later when each repo's
/// backoff runs out.
#[tokio::test]
async fn an_unreachable_github_stops_the_cycle_without_backing_off_a_repo() {
    let base: Url = "http://127.0.0.1:1/".parse().unwrap();
    let state = state_without_a_token();
    state.install_token(
        GhClient::new("t", base).unwrap(),
        "t",
        TokenSource::Database,
    );
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.aborted, Some(CycleAbort::Unreachable));
    assert_eq!((report.repos_failed, report.repos_tracked), (0, 2));
    for id in [ID_A, ID_B] {
        let (streak, backoff, error) = bookkeeping(&state, id).await;
        assert_eq!((streak, backoff), (0, None));
        assert_eq!(error.as_deref(), Some("Could not reach GitHub."));
    }
}

/// The budget is the token's, so a limit met while listing repos stops the
/// cycle exactly as one met while syncing them does.
#[tokio::test]
async fn a_rate_limit_at_discovery_closes_the_gate_and_stops_the_cycle() {
    let server = MockServer::start().await;
    let reset = Utc::now().timestamp() + 3600;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;

    let until = chrono::DateTime::from_timestamp(reset, 0).unwrap();
    assert_eq!(report.aborted, Some(CycleAbort::RateLimited { until }));
    assert_eq!(state.gate.blocked_until(), Some(until));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    // A limit is nobody's failure and passes by itself: nothing to note.
    assert_eq!(bookkeeping(&state, ID_A).await, (0, None, None));
}

/// The sync panel reads the cycle's outcome from `SyncStatus`, so a rate limit
/// has to arrive there as a kind with its deadline, not as a sentence, and with
/// how far the cycle got before it stopped.
#[tokio::test]
async fn a_rate_limited_cycle_hands_the_panel_its_deadline_and_progress() {
    let server = MockServer::start().await;
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    // A primary limit on B's first request: quota exhausted, reset at a fixed
    // instant, so the deadline the panel gets is known exactly.
    let reset = Utc::now().timestamp() + 3600;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_B}")))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str()),
        )
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    let report = run_cycle(state.clone()).await;

    let until = chrono::DateTime::from_timestamp(reset, 0).unwrap();
    assert_eq!(report.aborted, Some(CycleAbort::RateLimited { until }));
    let status = watchpost::state::lock_recover(&state.sync).clone();
    match status {
        SyncStatus::Done {
            ok,
            failed,
            skipped,
            tracked,
            aborted,
            ..
        } => {
            assert_eq!((ok, failed.len(), skipped, tracked), (1, 0, 0, 2));
            assert_eq!(aborted, Some(CycleAbort::RateLimited { until }));
        }
        other => panic!("expected Done, got {other:?}"),
    }
}

/// A repo in backoff is passed over quietly. Counting it is what lets the panel
/// say so, instead of reporting a cycle that synced nothing as a success.
#[tokio::test]
async fn a_repo_in_backoff_is_counted_as_skipped_not_synced() {
    let server = MockServer::start().await;
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    mount_full_repo(&server, ID_B, REPO_B).await;
    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;
    let until = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    state
        .db
        .call(move |c| queries::record_sync_err(c, ID_A, "Could not reach GitHub.", Some(&until)))
        .await
        .unwrap();

    let report = run_cycle(state.clone()).await;

    assert_eq!(
        (report.repos_ok, report.repos_skipped, report.repos_tracked),
        (1, 1, 2)
    );
    let status = watchpost::state::lock_recover(&state.sync).clone();
    match status {
        SyncStatus::Done {
            ok,
            failed,
            skipped,
            tracked,
            aborted,
            ..
        } => {
            assert_eq!((ok, failed.len(), skipped, tracked), (1, 0, 1, 2));
            assert_eq!(aborted, None);
        }
        other => panic!("expected Done, got {other:?}"),
    }
}

/// A repo list the cycle cannot read stops it with a category. The database
/// error's own words go to the log, never into the status a page renders.
#[tokio::test]
async fn an_unreadable_repo_list_stops_the_cycle_without_its_detail() {
    let server = MockServer::start().await;
    let state = state_for(&server);
    state
        .db
        .call(|c| c.execute_batch("DROP TABLE repos").map_err(Into::into))
        .await
        .unwrap();

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.aborted, Some(CycleAbort::Failed));
    let status = watchpost::state::lock_recover(&state.sync).clone();
    assert!(
        matches!(
            status,
            SyncStatus::Done {
                aborted: Some(CycleAbort::Failed),
                ..
            }
        ),
        "{status:?}"
    );
}

#[tokio::test]
async fn backfill_continues_past_failing_repo() {
    let server = MockServer::start().await;
    // A's stargazers 404 (unmounted); B's succeed.
    mount_stargazers(
        &server,
        REPO_B,
        &["2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"],
    )
    .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;

    backfill_stars_with_budget(&state, 100, &[ID_A, ID_B])
        .await
        .unwrap();

    assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 0);
    assert_eq!(repo_field::<i64>(&state, ID_B, "stars_synced").await, 1);
    // Two stars on the same day → one cumulative row of 2.
    assert_eq!(stars_on(&state, ID_B, "2026-01-01").await, Some(2));
    assert_eq!(stars_on(&state, ID_A, "2026-01-01").await, None);
}

#[tokio::test]
async fn backfill_partial_pages_not_marked_synced() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/stargazers")))
        .and(query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([
                    {"starred_at": "2026-01-01T10:00:00Z"},
                    {"starred_at": "2026-01-02T10:00:00Z"}
                ]))
                .insert_header(
                    "link",
                    format!(
                        "<{}/repos/{REPO_A}/stargazers?page=2>; rel=\"next\"",
                        server.uri()
                    ),
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/stargazers")))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"starred_at": "2026-01-03T10:00:00Z"}])),
        )
        .expect(0)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    // Budget of one page — page 2 is out of reach this cycle.
    backfill_stars_with_budget(&state, 1, &[ID_A])
        .await
        .unwrap();

    assert_eq!(
        repo_field::<i64>(&state, ID_A, "stars_synced").await,
        0,
        "truncated backfill must not be marked synced"
    );
    assert_eq!(stars_on(&state, ID_A, "2026-01-01").await, Some(1));
    assert_eq!(stars_on(&state, ID_A, "2026-01-02").await, Some(2));
    assert_eq!(stars_on(&state, ID_A, "2026-01-03").await, None);
    server.verify().await;
}

#[tokio::test]
async fn backfill_422_cap_marks_synced() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/stargazers")))
        .and(query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"starred_at": "2026-01-01T10:00:00Z"}]))
                .insert_header(
                    "link",
                    format!(
                        "<{}/repos/{REPO_A}/stargazers?page=2>; rel=\"next\"",
                        server.uri()
                    ),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    // GitHub's 40k-star pagination cap.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO_A}/stargazers")))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(422).set_body_string("pagination limit"))
        .expect(1)
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    backfill_stars_with_budget(&state, 100, &[ID_A])
        .await
        .unwrap();

    assert_eq!(
        repo_field::<i64>(&state, ID_A, "stars_synced").await,
        1,
        "capped repo must be marked synced so it is never retried"
    );
    assert_eq!(stars_on(&state, ID_A, "2026-01-01").await, Some(1));

    // Second pass must not re-attempt it at all: each page was asked for once.
    backfill_stars_with_budget(&state, 100, &[ID_A])
        .await
        .unwrap();
    server.verify().await;
}

/// A skipped repo's backoff can end while the cycle syncs the others. Its name
/// may belong to another repo by then, and no sync in this cycle has checked,
/// so the backfill must not take the stars it finds there for good.
#[tokio::test]
async fn a_repo_whose_backoff_ends_mid_cycle_is_not_backfilled_unchecked() {
    let server = MockServer::start().await;
    // Discovery is down, so nothing has moved A off the name it lost.
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount_full_repo(&server, ID_C, REPO_A).await;
    mount_stargazers(&server, REPO_A, &["2020-01-01T10:00:00Z"]).await;
    mount_full_repo(&server, ID_B, REPO_B).await;
    mount_stargazers(&server, REPO_B, &["2026-01-01T10:00:00Z"]).await;
    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;
    seed_tracked(&state, ID_B, REPO_B).await;
    let until = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    // The trigger stands in for the clock: A's backoff is over the moment B's
    // sync is recorded, with no sleep to race against.
    let expire = format!(
        "CREATE TRIGGER expire_a AFTER UPDATE OF last_synced_at ON repos WHEN NEW.id = {ID_B}
         BEGIN UPDATE repos SET backoff_until = '2020-01-01T00:00:00+00:00' WHERE id = {ID_A}; END"
    );
    state
        .db
        .call(move |c| {
            queries::record_sync_err(c, ID_A, "name reused", Some(&until))?;
            c.execute_batch(&expire).map_err(Into::into)
        })
        .await
        .unwrap();

    let report = run_cycle(state.clone()).await;

    assert_eq!((report.repos_ok, report.repos_skipped), (1, 1));
    let backoff: String = repo_field(&state, ID_A, "backoff_until").await;
    assert!(backoff.starts_with("2020"), "over by the time of backfill");
    assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 0);
    assert_eq!(stars_on(&state, ID_A, "2020-01-01").await, None);
    assert_eq!(repo_field::<i64>(&state, ID_B, "stars_synced").await, 1);
}

/// A repo ticked in Settings while a cycle runs is not on that cycle's list, so
/// nothing in it has checked whose name it carries. The next cycle does both.
#[tokio::test]
async fn a_repo_tracked_mid_cycle_waits_for_its_first_sync_before_the_backfill() {
    let server = MockServer::start().await;
    mount_discovery(
        &server,
        vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
    )
    .await;
    for (id, name) in [(ID_A, REPO_A), (ID_B, REPO_B)] {
        mount_full_repo(&server, id, name).await;
        mount_stargazers(&server, name, &["2026-01-01T10:00:00Z"]).await;
    }
    let state = state_for(&server);
    seed_tracked(&state, ID_B, REPO_B).await;
    // The trigger stands in for the user: A is ticked the moment B's sync is
    // recorded, after the cycle read its list and before the backfill.
    let tick = format!(
        "CREATE TRIGGER tick_a AFTER UPDATE OF last_synced_at ON repos WHEN NEW.id = {ID_B}
         BEGIN UPDATE repos SET tracked = 1 WHERE id = {ID_A}; END"
    );
    state
        .db
        .call(move |c| c.execute_batch(&tick).map_err(Into::into))
        .await
        .unwrap();

    let report = run_cycle(state.clone()).await;

    assert_eq!((report.repos_ok, report.repos_tracked), (1, 1));
    assert!(repo_field::<bool>(&state, ID_A, "tracked").await);
    assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 0);
    assert_eq!(stars_on(&state, ID_A, "2026-01-01").await, None);
    assert_eq!(repo_field::<i64>(&state, ID_B, "stars_synced").await, 1);

    let report = run_cycle(state.clone()).await;

    assert_eq!(report.repos_ok, 2);
    assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 1);
}

/// The syncs are done by the time the backfill runs, so its failures are easy
/// to swallow. A limit or a dead token met there still stops the cycle and is
/// reported, before the next repo's request.
#[tokio::test]
async fn a_failure_every_repo_shares_stops_the_star_backfill() {
    let reset = Utc::now().timestamp() + 3600;
    let until = chrono::DateTime::from_timestamp(reset, 0).unwrap();
    let limited = ResponseTemplate::new(403)
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-reset", reset.to_string().as_str());
    for (answer, abort, gate) in [
        (limited, CycleAbort::RateLimited { until }, Some(until)),
        (ResponseTemplate::new(401), CycleAbort::TokenRejected, None),
    ] {
        let server = MockServer::start().await;
        mount_discovery(
            &server,
            vec![repo_json(ID_A, REPO_A), repo_json(ID_B, REPO_B)],
        )
        .await;
        mount_full_repo(&server, ID_A, REPO_A).await;
        mount_full_repo(&server, ID_B, REPO_B).await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO_A}/stargazers")))
            .respond_with(answer)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO_B}/stargazers")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(0)
            .mount(&server)
            .await;
        let state = state_for(&server);
        seed_tracked(&state, ID_A, REPO_A).await;
        seed_tracked(&state, ID_B, REPO_B).await;

        let report = run_cycle(state.clone()).await;

        assert_eq!(report.aborted, Some(abort));
        assert_eq!(report.repos_ok, 2);
        assert_eq!(state.gate.blocked_until(), gate);
        assert_eq!(repo_field::<i64>(&state, ID_A, "stars_synced").await, 0);
        // Both syncs succeeded, and a failed backfill does not take that back.
        assert_eq!(bookkeeping(&state, ID_A).await, (0, None, None));
        server.verify().await;
    }
}

// ---------------------------------------------------------------------------
// Overlap guard
// ---------------------------------------------------------------------------

/// A tick that lands while a cycle is running must be dropped, not queued:
/// `try_run_cycle` returns `None` immediately and never touches the API.
#[tokio::test]
async fn overlapping_cycles_skip() {
    let server = MockServer::start().await;
    // Every endpoint is a hard failure if reached — the skipped call must not
    // issue a single request.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let state = state_for(&server);
    let held = state.sync_guard.clone().lock_owned().await;

    let skipped = try_run_cycle(state.clone()).await;
    assert!(skipped.is_none(), "a tick during a cycle must be skipped");

    drop(held);
    server.verify().await;
}

/// With the guard free the same entry point actually runs and reports.
#[tokio::test]
async fn try_run_cycle_runs_when_guard_free() {
    let server = MockServer::start().await;
    let state = state_for(&server);

    let report = try_run_cycle(state.clone()).await;

    assert_eq!(report, Some(CycleReport::default()));
    // The guard is released again, so the next tick is not skipped.
    assert!(state.sync_guard.try_lock().is_ok());
}

/// The startup collection and the cron tick both fire on an install that has
/// not been set up yet. Neither may leave the dashboard showing a sync that
/// did nothing — the status has to stay untouched.
#[tokio::test]
async fn a_cycle_without_a_token_does_nothing_and_leaves_the_status_idle() {
    let state = state_without_a_token();

    let report = run_cycle(Arc::clone(&state)).await;

    assert_eq!(report, CycleReport::default());
    assert!(matches!(
        *watchpost::state::lock_recover(&state.sync),
        SyncStatus::Idle
    ));
}

/// The star backfill is reached on its own, so it needs the same guard: an
/// unconfigured install has nothing to backfill from.
#[tokio::test]
async fn the_star_backfill_without_a_token_is_a_no_op() {
    let state = state_without_a_token();
    seed_tracked(&state, ID_A, REPO_A).await;

    assert!(
        backfill_stars_with_budget(&state, 10, &[ID_A])
            .await
            .is_ok()
    );
}

// ---- GHCR container pulls ---------------------------------------------------

/// Mount the public package page the scraper reads, with the markup shape
/// GitHub renders: "Total downloads" then the exact count in a title attr.
async fn mount_ghcr_page(server: &MockServer, name: &str, count: i64) {
    let short = name.split_once('/').unwrap().1;
    Mock::given(method("GET"))
        .and(path(format!("/{name}/pkgs/container/{short}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "<span>Total downloads</span>\n<h3 title=\"{count}\">{count}</h3>"
        )))
        .mount(server)
        .await;
}

#[tokio::test]
async fn container_pulls_are_scraped_and_stored() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    mount_ghcr_page(&server, REPO_A, 4321).await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;
    assert_eq!(report.repos_ok, 1);
    assert_eq!(report.repos_failed, 0);

    assert_eq!(
        scalar::<i64>(&state, "SELECT pull_count FROM container_pulls").await,
        4321
    );
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_A, "last_error").await,
        None
    );
}

/// Most repos ship no container image; their package page 404s and that must
/// be an ordinary clean sync, not a partial failure.
#[tokio::test]
async fn a_missing_container_package_is_a_clean_no_op() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    // No page mounted: wiremock answers 404.

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;
    assert_eq!(report.repos_ok, 1);
    assert_eq!(report.repos_failed, 0);

    assert_eq!(count(&state, "container_pulls").await, 0);
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_A, "last_error").await,
        None
    );
}

/// A failing scrape behaves like any failing endpoint: the sync is partial,
/// everything else still lands, and the repo is not locked out of the next
/// cycle.
#[tokio::test]
async fn a_ghcr_failure_is_partial_not_fatal() {
    let server = MockServer::start().await;
    mount_discovery(&server, vec![repo_json(ID_A, REPO_A)]).await;
    mount_full_repo(&server, ID_A, REPO_A).await;
    let short = REPO_A.split_once('/').unwrap().1;
    Mock::given(method("GET"))
        .and(path(format!("/{REPO_A}/pkgs/container/{short}")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let state = state_for(&server);
    seed_tracked(&state, ID_A, REPO_A).await;

    let report = run_cycle(state.clone()).await;
    assert_eq!(report.repos_failed, 1);

    // The API data still landed …
    assert_eq!(stars_on(&state, ID_A, &today()).await, Some(10));
    assert_eq!(
        scalar::<i64>(&state, "SELECT download_count FROM release_assets").await,
        12
    );
    // … only the pulls did not.
    assert_eq!(count(&state, "container_pulls").await, 0);

    let err = repo_field::<Option<String>>(&state, ID_A, "last_error")
        .await
        .expect("a failed scrape must record a partial error");
    assert!(err.contains("partial"), "got {err}");
    assert!(err.contains("ghcr"), "got {err}");
    assert!(!err.contains("http"), "page url leaked: {err}");
    assert_eq!(
        repo_field::<Option<String>>(&state, ID_A, "backoff_until").await,
        None
    );
    assert_eq!(repo_field::<i64>(&state, ID_A, "error_streak").await, 0);
}
