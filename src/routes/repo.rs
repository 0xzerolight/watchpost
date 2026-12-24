//! The repo page handler.
//!
//! Read-only and offline like the dashboard: everything comes from the last
//! collector cycle, so opening a repo page costs no GitHub budget.
//!
//! One route serves three responses. A plain request renders the whole page; an
//! htmx request naming one of the two sortable tables in `HX-Target` gets back
//! just that table. The data it loads is the same either way — the queries
//! are a handful of indexed reads against a local sqlite file, and branching
//! the load as well as the render would buy microseconds at the cost of a
//! second code path that only some requests exercise.
//!
//! Changing the period is not a request at all: the chart payload always spans
//! the repo's whole history and the client zooms by slicing it.

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use maud::Html;
use rusqlite::Connection;
use serde::Deserialize;
use url::Url;

use crate::charts::{self, OptionalChart};
use crate::csrf::CsrfToken;
use crate::db::queries;
use crate::errors::{AppError, DbError};
use crate::routes::PathId;
use crate::routes::html::repo::{
    ChartPayload, ChartSeries, KpiData, PopularParams, RepoView, Sort, popular_table, repo_body,
};
use crate::routes::html::{ALL_MIN_DAYS, NavItem, base, get_hx_target, parse_days};
use crate::state::AppState;
use crate::timeline;
use crate::types::{Event, Metric, PopularItem, PopularKind, RepoOverview};

#[derive(Debug, Default, Deserialize)]
pub struct RepoParams {
    /// Kept as a string so an unparseable value falls back to the default
    /// instead of failing the extractor with a 400 — see [`parse_days`].
    days: Option<String>,
    rsort: Option<String>,
    rdir: Option<String>,
    psort: Option<String>,
    pdir: Option<String>,
}

/// Which of the page's swap targets the request wants, if any.
enum Fragment {
    /// `#refs-table` or `#paths-table` — one table, after a sort.
    Table(PopularKind),
    /// No htmx target watchpost recognises: the whole page.
    Full,
}

/// GET /repos/{id}
///
/// Query parameters:
/// * `days` ∈ {7, 30, 90, 365, -1}, default `-1` ("all"). It selects the
///   client's initial zoom only: the payload always spans the repo's whole
///   history, from its first observed day to today, floored at
///   [`ALL_MIN_DAYS`]. Anything else — junk, an off-allowlist number, an empty
///   value — falls back to the default rather than being clamped, so a mistyped
///   URL opens on the full history instead of an arbitrary window.
/// * `rsort`/`rdir` and `psort`/`pdir` order the referrer and path tables. Both
///   are allowlisted the same way (see [`Sort::parse`]).
///
/// A repeated key is the one thing the all-optional params still reject, so the
/// rejection is taken here and read as no parameters at all: axum's own answer
/// is a text/plain 400.
pub async fn repo_page(
    State(state): State<Arc<AppState>>,
    PathId(repo_id): PathId<i64>,
    params: Result<Query<RepoParams>, QueryRejection>,
    csrf: CsrfToken,
    headers: HeaderMap,
) -> Result<Html, AppError> {
    let Query(params) = params.unwrap_or_default();
    let selected = parse_days(params.days.as_deref());
    let refs_sort = Sort::parse(
        PopularKind::Referrers,
        params.rsort.as_deref(),
        params.rdir.as_deref(),
    );
    let paths_sort = Sort::parse(
        PopularKind::Paths,
        params.psort.as_deref(),
        params.pdir.as_deref(),
    );

    let loaded = state
        .db
        .call(move |c| load(c, repo_id, selected))
        .await?
        .ok_or(AppError::NotFound)?;

    let mut page = loaded;
    refs_sort.apply(&mut page.referrers);
    paths_sort.apply(&mut page.paths);
    let github = state
        .cfg
        .github_page_base
        .as_ref()
        .and_then(|base| github_url(base, &page.repo.name));

    let view = RepoView {
        repo: &page.repo,
        payload: &page.payload,
        kpis: &page.kpis,
        referrers: &page.referrers,
        paths: &page.paths,
        events: &page.events,
        kinds: &page.kinds,
        repos: &page.repos,
        github_url: github.as_deref(),
        popular: PopularParams {
            repo_id,
            repo_name: &page.repo.name,
            refs_sort,
            paths_sort,
            days: selected,
        },
        tz: state.cfg.timezone,
    };

    Ok(match fragment(&headers) {
        Fragment::Table(kind) => popular_table(kind, view.rows(kind), &view.popular),
        // `Repo`, not `None`: a repo page lives inside the Repositories
        // section, and the nav says so.
        Fragment::Full => base(&page.repo.name, NavItem::Repo, &csrf, repo_body(&view)),
    })
}

/// Everything one repo page render needs, in one hop to the blocking pool.
struct PageData {
    repo: RepoOverview,
    payload: ChartPayload,
    kpis: KpiData,
    referrers: Vec<PopularItem>,
    paths: Vec<PopularItem>,
    events: Vec<Event>,
    kinds: Vec<String>,
    repos: Vec<(i64, String)>,
}

/// `None` means no such repo — the handler turns that into a 404.
///
/// The repo is looked up through `repo_overview_one`, so the page exists for
/// exactly the repos the dashboard links to: an untracked or upstream-hidden
/// repo has no page, even though its history is still on disk.
fn load(conn: &Connection, repo_id: i64, selected: i64) -> Result<Option<PageData>, DbError> {
    let Some(repo) = queries::repo_overview_one(conn, repo_id)? else {
        return Ok(None);
    };
    let window = all_window(conn, repo_id)?;
    let hidden =
        charts::resolve(queries::get_setting(conn, queries::HIDDEN_CHARTS_KEY)?.as_deref());
    let payload = chart_payload(conn, repo_id, window, selected, &hidden)?;
    let events = queries::timeline(conn, repo_id)?;
    let downloads_gained = values(queries::dense_downloads_gained(conn, repo_id, window)?);
    Ok(Some(PageData {
        repo,
        // Derived from the payload it ships beside, so the tiles and the
        // charts always describe the same series. Downloads growth is the one
        // figure the charts do not plot: see `KpiData::of`.
        kpis: KpiData::of(&payload.series, &downloads_gained),
        payload,
        // All-time whatever `selected` is: these tables ignore the charts'
        // period.
        referrers: queries::popular_items(conn, repo_id, PopularKind::Referrers)?,
        paths: queries::popular_items(conn, repo_id, PopularKind::Paths)?,
        kinds: timeline::kinds(&events),
        events,
        // The switcher's list, from the dashboard's own query so the two
        // order repos the same way. Inside this closure, so a render is still
        // one trip to the database.
        repos: queries::repo_overview(conn)?
            .into_iter()
            .map(|repo| (repo.repo_id, repo.name))
            .collect(),
    }))
}

/// How many days the payload spans: the repo's whole history, measured from
/// its first observation. Every render uses this window whatever period is
/// selected, so the client can zoom without asking for more data. The events
/// section's own loader reads its impact series over this same window, so a
/// swapped row's impact line matches the page's.
///
/// [`queries::history_span`] is the measure itself, shared with the export;
/// the [`ALL_MIN_DAYS`] floor is the page's alone, because a one-column chart
/// looks broken and a short data file does not.
pub(crate) fn all_window(conn: &Connection, repo_id: i64) -> Result<u32, DbError> {
    Ok(queries::history_span(conn, repo_id)?.max(ALL_MIN_DAYS))
}

/// Build the `#chart-data` payload over `window` days ending today, opening at
/// the `selected` period.
///
/// Every series is dense and the same length as `labels`, which the client
/// relies on three times: a category axis needs one label per point, event
/// markers are positioned by looking their date up in `labels`, and a zoom is a
/// tail slice taken across all of them in lockstep.
///
/// A chart in `hidden` is not read at all, so its series is absent from the
/// payload rather than present and unused.
fn chart_payload(
    conn: &Connection,
    repo_id: i64,
    window: u32,
    selected: i64,
    hidden: &[OptionalChart],
) -> Result<ChartPayload, DbError> {
    let stars = queries::dense_series(conn, repo_id, Metric::Stars, window)?;
    let labels = stars.iter().map(|(date, _)| date.clone()).collect();
    let metric = |metric| -> Result<Vec<Option<i64>>, DbError> {
        Ok(values(queries::dense_series(
            conn, repo_id, metric, window,
        )?))
    };
    let optional = |chart: OptionalChart| {
        (!hidden.contains(&chart))
            .then(|| metric(chart.metric()))
            .transpose()
    };
    Ok(ChartPayload {
        days: selected,
        labels,
        series: ChartSeries {
            stars: values(stars),
            views_count: metric(Metric::ViewsCount)?,
            views_uniques: metric(Metric::ViewsUniques)?,
            clones_count: metric(Metric::ClonesCount)?,
            clones_uniques: metric(Metric::ClonesUniques)?,
            downloads_total: values(queries::dense_downloads_total(conn, repo_id, window)?),
            pulls_total: values(queries::dense_container_pulls(conn, repo_id, window)?),
            forks: optional(OptionalChart::Forks)?,
            watchers: optional(OptionalChart::Watchers)?,
            issues: optional(OptionalChart::Issues)?,
            prs: optional(OptionalChart::Prs)?,
        },
    })
}

fn values(rows: Vec<(String, Option<i64>)>) -> Vec<Option<i64>> {
    rows.into_iter().map(|(_, value)| value).collect()
}

/// The repo's page on GitHub: the configured page base plus `owner/name`, one
/// path segment each.
///
/// Segment by segment rather than `Url::join(name)`: a join reads its argument
/// as a relative URL, so a name holding `:` or `..` would be interpreted
/// rather than encoded, and the name comes from GitHub, not from us. `None`
/// for a base that cannot take path segments, where no link beats a wrong
/// one.
fn github_url(base: &Url, name: &str) -> Option<String> {
    let mut url = base.clone();
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(name.split('/'));
    Some(url.into())
}

/// htmx sends the bare element id in `HX-Target`; the `#` is stripped so a
/// hand-written selector matches too. An unrecognised target — including the
/// `#period-scope` this route used to answer — gets the whole page, which is
/// always a correct if oversized response to a GET.
fn fragment(headers: &HeaderMap) -> Fragment {
    match get_hx_target(headers).map(|target| target.trim_start_matches('#')) {
        Some("refs-table") => Fragment::Table(PopularKind::Referrers),
        Some("paths-table") => Fragment::Table(PopularKind::Paths),
        _ => Fragment::Full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_github_link_is_the_page_base_plus_the_name() {
        let base: Url = "https://github.com".parse().unwrap();
        assert_eq!(
            github_url(&base, "0xzerolight/anki_miner").as_deref(),
            Some("https://github.com/0xzerolight/anki_miner")
        );
    }

    /// The name comes from GitHub, not from us: each part is encoded as a
    /// path segment and never read as a URL of its own.
    #[test]
    fn a_name_is_encoded_segment_by_segment_never_interpreted() {
        let base: Url = "https://github.com/".parse().unwrap();
        assert_eq!(
            github_url(&base, "octo/<x> y").as_deref(),
            Some("https://github.com/octo/%3Cx%3E%20y")
        );
        // `Url::join` would have read this as a scheme and left github.com.
        assert_eq!(
            github_url(&base, "javascript:alert(1)").as_deref(),
            Some("https://github.com/javascript:alert(1)")
        );
    }
}
