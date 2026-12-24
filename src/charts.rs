//! The charts a reader can switch off: forks, watchers, open issues and open
//! PRs.
//!
//! Stars, views, clones, downloads and container pulls are what the app is
//! for and always show when observed. These four describe the project rather
//! than its reach, and not everyone wants them on the page, so each one has a
//! checkbox in Settings. As in [`crate::landing`], the list, its parser and the
//! stored form live in one file, so a checkbox can never be offered that the
//! parser then refuses.
//!
//! It is a display choice only. The collector never reads it: the figures are
//! sampled on every sync whether or not they show, so a chart switched back on
//! has no hole in it. Turning collection off with the chart was rejected,
//! because a day that was not sampled cannot be fetched later.

use crate::db::queries;
use crate::state::AppState;
use crate::types::Metric;

/// Every chart with a switch, in render order: on the repo page and in
/// Settings alike.
pub const OPTIONAL_CHARTS: [OptionalChart; 4] = [
    OptionalChart::Forks,
    OptionalChart::Watchers,
    OptionalChart::Issues,
    OptionalChart::Prs,
];

/// A chart the reader may switch off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionalChart {
    Forks,
    Watchers,
    Issues,
    Prs,
}

impl OptionalChart {
    /// What goes in the database, and in the checkbox's `value`.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Forks => "forks",
            Self::Watchers => "watchers",
            Self::Issues => "issues",
            Self::Prs => "prs",
        }
    }

    /// The chart's name, on its tile and beside its checkbox: one name for the
    /// thing being switched and the switch.
    pub fn label(self) -> &'static str {
        match self {
            Self::Forks => "Forks",
            Self::Watchers => "Watchers",
            Self::Issues => "Open issues",
            Self::Prs => "Open PRs",
        }
    }

    /// The stored counter the chart plots.
    pub fn metric(self) -> Metric {
        match self {
            Self::Forks => Metric::Forks,
            Self::Watchers => Metric::Watchers,
            Self::Issues => Metric::Issues,
            Self::Prs => Metric::Prs,
        }
    }

    /// The allowlist, over the same array the checkboxes are rendered from.
    pub fn from_slug(raw: &str) -> Option<Self> {
        OPTIONAL_CHARTS
            .into_iter()
            .find(|chart| chart.slug() == raw)
    }
}

/// The hidden charts as the settings table holds them: `"watchers,prs"`.
///
/// The hidden ones rather than the shown ones, so nothing stored means
/// everything shows, and a chart added in a later version starts out shown on
/// an install that has already saved a choice.
pub fn to_setting(hidden: &[OptionalChart]) -> String {
    let slugs: Vec<&str> = hidden.iter().map(|chart| chart.slug()).collect();
    slugs.join(",")
}

/// Turn whatever the settings table holds into the hidden charts.
///
/// A slug that names no chart is a warning and is skipped: a hand-edited
/// database must not be able to take the repo page down.
pub fn resolve(stored: Option<&str>) -> Vec<OptionalChart> {
    stored
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|slug| !slug.is_empty())
        .filter_map(|slug| {
            let chart = OptionalChart::from_slug(slug);
            if chart.is_none() {
                tracing::warn!(chart = slug, "stored hidden chart is not a known chart");
            }
            chart
        })
        .collect()
}

/// The charts a submitted form leaves hidden: every one whose box did not
/// arrive ticked, since an unticked box sends nothing. `None` when a value
/// names no chart, which the form cannot send.
pub fn hidden_by_form(body: &str) -> Option<Vec<OptionalChart>> {
    let ticked = url::form_urlencoded::parse(body.as_bytes())
        .filter(|(key, _)| key == "chart")
        .map(|(_, value)| OptionalChart::from_slug(&value))
        .collect::<Option<Vec<_>>>()?;
    Some(
        OPTIONAL_CHARTS
            .into_iter()
            .filter(|chart| !ticked.contains(chart))
            .collect(),
    )
}

/// The charts this install hides right now. A failed read is none and an
/// `error!`, the treatment [`crate::landing::current`] gives the start page.
pub async fn hidden_now(state: &AppState) -> Vec<OptionalChart> {
    let stored = state
        .db
        .call(|c| queries::get_setting(c, queries::HIDDEN_CHARTS_KEY))
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "could not read the hidden charts");
            None
        });
    resolve(stored.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_chart_is_one_the_parser_accepts() {
        for chart in OPTIONAL_CHARTS {
            assert_eq!(OptionalChart::from_slug(chart.slug()), Some(chart));
            assert_eq!(resolve(Some(chart.slug())), [chart]);
        }
        assert_eq!(
            resolve(Some(&to_setting(&OPTIONAL_CHARTS))),
            OPTIONAL_CHARTS
        );
    }

    #[test]
    fn nothing_stored_hides_nothing() {
        assert_eq!(resolve(None), []);
        assert_eq!(resolve(Some("")), []);
    }

    #[test]
    fn a_stored_chart_nobody_knows_is_skipped_and_the_rest_still_count() {
        assert_eq!(
            resolve(Some("stars, watchers ,nope,prs")),
            [OptionalChart::Watchers, OptionalChart::Prs]
        );
    }

    #[test]
    fn a_box_that_did_not_arrive_is_a_hidden_chart() {
        assert_eq!(
            hidden_by_form("chart=forks&chart=prs"),
            Some(vec![OptionalChart::Watchers, OptionalChart::Issues])
        );
        assert_eq!(hidden_by_form(""), Some(OPTIONAL_CHARTS.to_vec()));
        assert_eq!(hidden_by_form("chart=forks&chart=stars"), None);
    }

    /// Every one of them is a level, so a day without a sync is a flat line
    /// on its chart. A rate here would be carried forward into invented days.
    #[test]
    fn every_optional_chart_plots_a_level() {
        for chart in OPTIONAL_CHARTS {
            assert!(chart.metric().carries_forward(), "{chart:?}");
        }
    }
}
