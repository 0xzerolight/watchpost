//! The two JSON islands the charts are drawn from: `#chart-data` and
//! `#events-data`.

use serde::Serialize;

use crate::charts::OptionalChart;
use crate::types::{Event, EventSource};

// ---------------------------------------------------------------------------
// Payloads the client reads
// ---------------------------------------------------------------------------

/// The `#chart-data` island. Dense by construction: `labels` has one entry per
/// UTC day in the window and every series is the same length, so the client
/// plots against a category axis and can map an event date to a column index.
///
/// `labels` and `series` always cover the repo's whole history ("All"),
/// whatever period is selected — the client zooms by slicing their tail, so a
/// period change costs no request. `days` is the *selected* period (one of
/// [`crate::routes::html::PERIODS`]), i.e. how much of that tail to show on
/// first render.
#[derive(Debug, Serialize)]
pub struct ChartPayload {
    pub days: i64,
    pub labels: Vec<String>,
    pub series: ChartSeries,
}

/// The plotted series. `None` in a series is a genuine "not observed" gap the
/// client renders as a break (`spanGaps: false`); it is never a stand-in for
/// zero. The last four are [`OptionalChart`]s: there, `None` in place of the
/// whole series means the chart is switched off, and the island omits its key.
///
/// Field names are the wire contract with `CHART_SPECS` in `assets/app.js` —
/// renaming one here silently empties a chart there. A new series needs a
/// field here, a place in `cards()` or `more_cards()` and a dataset in
/// `CHART_SPECS`; a new canvas id also needs its own arm in
/// `KpiData::figures` and in [`ChartSeries::primary`].
#[derive(Debug, Serialize)]
pub struct ChartSeries {
    pub stars: Vec<Option<i64>>,
    pub views_count: Vec<Option<i64>>,
    pub views_uniques: Vec<Option<i64>>,
    pub clones_count: Vec<Option<i64>>,
    pub clones_uniques: Vec<Option<i64>>,
    pub downloads_total: Vec<Option<i64>>,
    pub pulls_total: Vec<Option<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forks: Option<Vec<Option<i64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watchers: Option<Vec<Option<i64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issues: Option<Vec<Option<i64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prs: Option<Vec<Option<i64>>>,
}

/// One chart card: title, canvas id, and whether any of its series was ever
/// observed.
pub(super) type Card = (&'static str, &'static str, bool);

impl ChartSeries {
    fn observed(series: &[&[Option<i64>]]) -> bool {
        series.iter().any(|s| s.iter().any(|v| v.is_some()))
    }

    /// The main chart cards in render order. A card with nothing observed is
    /// not rendered at all — a blank axis-less pane says nothing.
    pub(super) fn cards(&self) -> [Card; 5] {
        [
            ("Stars", "chart_stars", Self::observed(&[&self.stars])),
            (
                "Views",
                "chart_views",
                Self::observed(&[&self.views_count, &self.views_uniques]),
            ),
            (
                "Clones",
                "chart_clones",
                Self::observed(&[&self.clones_count, &self.clones_uniques]),
            ),
            (
                "Downloads",
                "chart_downloads",
                Self::observed(&[&self.downloads_total]),
            ),
            (
                "Container pulls",
                "chart_pulls",
                Self::observed(&[&self.pulls_total]),
            ),
        ]
    }

    /// The [`OptionalChart`] cards, which get a quieter row of their own under
    /// the main one: nine equal tiles would bury the figures people come for.
    /// One that is switched off is as absent as one never observed.
    pub(super) fn more_cards(&self) -> [Card; 4] {
        let card = |chart: OptionalChart, canvas_id, series: &Option<Vec<Option<i64>>>| {
            let observed = series.as_deref().is_some_and(|s| Self::observed(&[s]));
            (chart.label(), canvas_id, observed)
        };
        [
            card(OptionalChart::Forks, "chart_forks", &self.forks),
            card(OptionalChart::Watchers, "chart_watchers", &self.watchers),
            card(OptionalChart::Issues, "chart_issues", &self.issues),
            card(OptionalChart::Prs, "chart_prs", &self.prs),
        ]
    }

    /// Every card the page renders, main row first.
    pub(super) fn observed_cards(&self) -> impl Iterator<Item = Card> {
        self.cards()
            .into_iter()
            .chain(self.more_cards())
            .filter(|&(_, _, observed)| observed)
    }

    /// Whether any day of any series was actually observed.
    ///
    /// `labels` cannot answer this: the window is floored at a month, so a repo
    /// that has never been synced still gets thirty labelled days of nothing.
    /// Only a `Some` anywhere means there is something to plot.
    pub(super) fn any_observed(&self) -> bool {
        self.observed_cards().next().is_some()
    }

    /// The default hero panel: the first observed card in render order, which
    /// starts at Stars. `None` with nothing observed — the section renders an
    /// empty state instead.
    pub(super) fn default_canvas(&self) -> Option<&'static str> {
        self.observed_cards()
            .next()
            .map(|(_, canvas_id, _)| canvas_id)
    }

    /// The series a tile's figure is read from, by canvas id: the one its
    /// "since" date comes from. The arms mirror [`KpiData::figures`](super::KpiData::figures).
    pub(super) fn primary(&self, canvas_id: &str) -> &[Option<i64>] {
        match canvas_id {
            "chart_views" => &self.views_count,
            "chart_clones" => &self.clones_count,
            "chart_downloads" => &self.downloads_total,
            "chart_pulls" => &self.pulls_total,
            "chart_forks" => self.forks.as_deref().unwrap_or_default(),
            "chart_watchers" => self.watchers.as_deref().unwrap_or_default(),
            "chart_issues" => self.issues.as_deref().unwrap_or_default(),
            "chart_prs" => self.prs.as_deref().unwrap_or_default(),
            _ => &self.stars,
        }
    }
}

/// One entry of the `#events-data` island — what the chart's marker plugin
/// needs, not the whole event row.
#[derive(Debug, Serialize)]
pub struct EventMarker {
    pub id: i64,
    pub date: String,
    pub kind: Option<String>,
    pub title: String,
    /// Set on a release GitHub reported. It draws a smaller dot, and `id` is
    /// then the release's: the row is `release-row-{id}`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub release: bool,
}

impl From<&Event> for EventMarker {
    fn from(e: &Event) -> Self {
        EventMarker {
            id: e.id,
            date: e.date.clone(),
            kind: e.kind.clone(),
            title: e.title.clone(),
            release: e.source == EventSource::GitHub,
        }
    }
}
