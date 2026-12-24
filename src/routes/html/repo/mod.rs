//! Markup for the repo page: the charts and popular tables, plus the editable
//! event timeline.
//!
//! The page has three swap targets, and each one is a wrapper this module
//! renders: `#refs-table` and `#paths-table` (one sortable table each), and
//! `#events-section` (the whole timeline, which every event mutation replaces).
//! A handler that answers an htmx request re-renders exactly one of them, so
//! every function here is callable on its own rather than only as part of the
//! whole page — the two `<tr>` renderers ([`event_row`],
//! [`event_form_row`]) are swapped in on their own too,
//! by the per-row edit and cancel buttons.
//!
//! Changing the period is *not* one of them: the payload carries the repo's
//! whole history, so the selector is a client-side zoom over data the page
//! already has (see `setPeriod` in assets/app.js) rather than a round trip.

mod event_form;
mod events;
mod impact;
mod metrics;
mod payload;
mod popular;

use chrono_tz::Tz;
use maud::{Html, html};

use crate::routes::html::{Placement, error_glyph, slash_breaks};
use crate::types::{Event, PopularItem, PopularKind, RepoOverview};
use crate::urlcheck::validate_event_url;

pub use event_form::{EventDraft, EventErrors, KIND_MAX_CHARS, event_form_row};
pub use events::{EventsView, event_row, events_section, older_rows};
pub use impact::{EventImpact, ImpactSeries, Overlap, event_impact};
pub(super) use metrics::kpi_caption;
pub use metrics::{KpiData, LevelFigures};
pub use payload::{ChartPayload, ChartSeries, EventMarker};
pub use popular::{PopularParams, Sort, SortDir, SortKey, popular_table};

use metrics::charts_section;
use popular::popular_section;

/// How many rows a long table shows before its toggle. The traffic tables and
/// the events table share it, so the page reads in one unit everywhere. Rows
/// past it still render; the client collapses them, so with JavaScript off
/// every row shows.
pub const SHOWN_ROWS: usize = 10;

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// Everything the repo page renders from. Borrowed rather than owned: the
/// handler builds the data once and hands it to whichever of the three
/// renderers the request asked for.
pub struct RepoView<'a> {
    pub repo: &'a RepoOverview,
    pub payload: &'a ChartPayload,
    /// The KPI tiles' figures, derived from `payload.series` by
    /// [`KpiData::of`] so the tiles and the charts can never disagree.
    pub kpis: &'a KpiData,
    pub referrers: &'a [PopularItem],
    pub paths: &'a [PopularItem],
    pub events: &'a [Event],
    /// Distinct event kinds on this repo, for the filter chips and datalist.
    pub kinds: &'a [String],
    /// Every tracked repo as `(id, name)`, ordered by name like the
    /// dashboard, for the switcher and previous/next.
    pub repos: &'a [(i64, String)],
    /// This repo on GitHub. The handler builds it from the configured page
    /// base, so the template never sees `Config`. `None` on a GitHub
    /// Enterprise install, whose repositories have no github.com page.
    pub github_url: Option<&'a str>,
    pub popular: PopularParams<'a>,
    /// Display zone, for the new-event date default. The chart columns below
    /// are UTC day keys and stay that way.
    pub tz: Tz,
}

impl RepoView<'_> {
    pub fn rows(&self, kind: PopularKind) -> &[PopularItem] {
        match kind {
            PopularKind::Referrers => self.referrers,
            PopularKind::Paths => self.paths,
        }
    }
}

/// The full page body, for wrapping in [`super::base`].
///
/// The header is written out here instead of going through `page_header`,
/// which takes its title as text. This title carries markup: the
/// sync-failure glyph beside the name. It keeps that function's shape (the
/// same `wp-page-header`, `hgroup` and `wp-actions`), so the shared rules
/// style both.
///
/// The crumb sits above the header as its own landmark. Inside the `hgroup`
/// it would make the title a middle child, which Pico styles as a muted
/// subtitle whenever there is no description after it.
pub fn repo_body(view: &RepoView) -> Html {
    let repo = view.repo;
    // `homepage` is set by the upstream repo owner on GitHub, so it is
    // untrusted: a `javascript:` value would survive maud's escaping as a
    // working href. Reuse the event-URL validator (http/https allowlist);
    // anything else — including empty — renders no link at all.
    let homepage = repo
        .homepage
        .as_ref()
        .filter(|homepage| validate_event_url(homepage).is_ok());
    html! {
        // Where this page sits, and the one-click way up. The nav marks the
        // section too (`NavItem::Repo`).
        nav class="wp-crumb" aria-label="Breadcrumb" {
            a href="/repos" data-period-link { "Repositories" }
            span aria-hidden="true" { " /" }
        }
        header class="wp-page-header" {
            hgroup {
                h1 {
                    (slash_breaks(&repo.name))
                    @if let Some(error) = &repo.last_error {
                        " "
                        span class="wp-title-glyph" { (error_glyph(error, Placement::Left)) }
                    }
                }
                @if let Some(description) = &repo.description {
                    p { (description) }
                }
            }
            div class="wp-actions" {
                (repo_nav(view.popular.repo_id, view.repos))
                @if let Some(github) = view.github_url {
                    a href=(github) rel="noopener noreferrer" class="wp-small" {
                        "GitHub" span aria-hidden="true" { " ↗" }
                    }
                }
                @if let Some(homepage) = homepage {
                    a href=(homepage) rel="noopener noreferrer" class="wp-small" { (homepage) }
                }
                (export_links(view.popular.repo_id))
            }
        }
        (charts_section(view))
        (popular_section(view))
        (events_section(&EventsView {
            repo_id: view.popular.repo_id,
            events: view.events,
            kinds: view.kinds,
            draft: None,
            flash: None,
            impact: Some(ImpactSeries {
                labels: &view.payload.labels,
                views: &view.payload.series.views_count,
                stars: &view.payload.series.stars,
            }),
            tz: view.tz,
        }))
    }
}

/// The two download links, as one compact group: "Export CSV · JSON".
///
/// Plain anchors carrying `download`, deliberately without `hx-get`: htmx
/// would swap a CSV body into the page instead of saving it, and the
/// `Content-Disposition` the routes send is only honoured by a real
/// navigation. They also carry no period — the file is the whole history,
/// which is the reason it exists.
fn export_links(repo_id: i64) -> Html {
    html! {
        span class="wp-export wp-small wp-muted" {
            "Export "
            a href=(format!("/repos/{repo_id}/export.csv")) download { "CSV" }
            " · "
            a href=(format!("/repos/{repo_id}/export.json")) download { "JSON" }
        }
    }
}

/// Previous, the switcher and next: a walk through every tracked repo in the
/// dashboard's order (by name) without going back to the dashboard.
///
/// A Pico `details.dropdown` rather than a `<select>`: the entries are links,
/// so the switcher works with JavaScript off and an entry opens in a new tab.
/// `dropdown` is Pico's vendored class, the one unprefixed class here. The
/// group is absent with fewer than two repos, where there is nowhere to go.
/// Every link carries `data-period-link`, so the client can carry the chosen
/// period along. Previous and Next name their repo for a screenreader. On
/// screen the arrow and the word are enough, because the name is one click
/// away in the switcher.
fn repo_nav(current: i64, repos: &[(i64, String)]) -> Html {
    if repos.len() < 2 {
        return html! {};
    }
    let here = repos.iter().position(|(id, _)| *id == current);
    let prev = here
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| repos.get(i));
    let next = here.and_then(|i| repos.get(i + 1));
    html! {
        div class="wp-repo-nav" {
            @if let Some((id, name)) = prev {
                a href=(format!("/repos/{id}")) data-period-link rel="prev" {
                    span aria-hidden="true" { "‹ " }
                    "Previous"
                    span class="wp-visually-hidden" { ": " (name) }
                }
            }
            details class="dropdown wp-switch" {
                summary { "Switch repository" }
                ul {
                    @for (id, name) in repos {
                        li {
                            a href=(format!("/repos/{id}")) data-period-link
                                aria-current=[(*id == current).then_some("page")] {
                                (slash_breaks(name))
                            }
                        }
                    }
                }
            }
            @if let Some((id, name)) = next {
                a href=(format!("/repos/{id}")) data-period-link rel="next" {
                    "Next"
                    span class="wp-visually-hidden" { ": " (name) }
                    span aria-hidden="true" { " ›" }
                }
            }
        }
    }
}

/// The label of the first day `values` was observed, if it ever was.
///
/// Where an "All" figure starts. The payload's labels open at the floor of a
/// month even for a repo first seen last week, so the first label is not the
/// answer; the first `Some` is.
fn first_observed<'a>(labels: &'a [String], values: &[Option<i64>]) -> Option<&'a str> {
    values
        .iter()
        .position(Option::is_some)
        .and_then(|i| labels.get(i))
        .map(String::as_str)
}

/// The toggle for a table's rows past [`SHOWN_ROWS`].
///
/// It ships `hidden`, so with JavaScript off nothing offers to hide rows that
/// nothing would hide. The client unhides it when it collapses the table, and
/// swaps its label between the two `data-more-*` texts. `aria-expanded`
/// starts true because, until the client acts, every row is showing.
fn more_toggle(show: &str, hide: &str) -> Html {
    html! {
        button type="button" class="secondary outline wp-more-toggle" data-more-toggle
            data-more-show=(show) data-more-hide=(hide) aria-expanded="true" hidden { (show) }
    }
}

/// Fixtures the sections' unit tests share.
#[cfg(test)]
mod testing {
    use super::*;
    use crate::routes::html::ALL_DAYS;
    use crate::types::EventSource;

    pub(super) fn params() -> PopularParams<'static> {
        PopularParams {
            repo_id: 1,
            repo_name: "octo/x",
            refs_sort: Sort::parse(PopularKind::Referrers, None, None),
            paths_sort: Sort::parse(PopularKind::Paths, None, None),
            days: ALL_DAYS,
        }
    }

    /// Byte offset of `needle` in `out`, for asserting order.
    pub(super) fn at(out: &str, needle: &str) -> usize {
        out.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found in {out}"))
    }

    pub(super) fn events_view<'a>(events: &'a [Event], kinds: &'a [String]) -> EventsView<'a> {
        EventsView {
            repo_id: 1,
            events,
            kinds,
            draft: None,
            flash: None,
            impact: None,
            tz: Tz::UTC,
        }
    }

    pub(super) fn from_github(id: i64, date: &str) -> Event {
        Event {
            title: format!("v{id}"),
            url: Some(format!("https://github.com/o/r/releases/tag/v{id}")),
            kind: Some("release".into()),
            source: EventSource::GitHub,
            ..dated(id, date)
        }
    }

    pub(super) fn dated(id: i64, date: &str) -> Event {
        Event {
            id,
            repo_id: 1,
            date: date.into(),
            title: format!("e{id}"),
            notes: String::new(),
            url: None,
            kind: None,
            created_at: String::new(),
            updated_at: String::new(),
            source: EventSource::Owner,
        }
    }
}
