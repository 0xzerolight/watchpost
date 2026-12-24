//! The Metrics section: the KPI tiles and the hero chart panels.

use maud::{Html, html};

use super::payload::Card;
use super::{ChartSeries, RepoView, first_observed};
use crate::routes::html::{
    ALL_DAYS, PERIOD_COUNT, PERIODS, date_stamp, delta_badge, empty_state, figure, grouped,
    json_script, neutral_delta_badge, period_select, plural,
};
use crate::series::{
    downloads_removed, growth_per_period, last_observed, per_period, sum_observed,
};

/// The KPI tiles' figures, one struct per page render.
///
/// Derived from the same dense series the `#chart-data` island ships, by the
/// same [`crate::series`] arithmetic the analytics page uses — the server
/// stays the single source of these numbers, and the client's entire part is
/// the `hidden` flip `updatePeriodValues` already does for the leaderboard.
#[derive(Debug)]
pub struct KpiData {
    pub stars_level: Option<i64>,
    pub stars_growth: [Option<i64>; PERIOD_COUNT],
    pub views: [Option<i64>; PERIOD_COUNT],
    pub clones: [Option<i64>; PERIOD_COUNT],
    pub downloads_level: Option<i64>,
    pub downloads_delta: [Option<i64>; PERIOD_COUNT],
    /// [`downloads_removed`]: what [`downloads_note`] says left the total.
    pub downloads_removed: [Option<i64>; PERIOD_COUNT],
    pub pulls_level: Option<i64>,
    pub pulls_delta: [Option<i64>; PERIOD_COUNT],
    pub forks: LevelFigures,
    pub watchers: LevelFigures,
    pub issues: LevelFigures,
    pub prs: LevelFigures,
}

/// An optional tile's figures: the newest reading and its growth per period.
#[derive(Debug)]
pub struct LevelFigures {
    pub level: Option<i64>,
    pub growth: [Option<i64>; PERIOD_COUNT],
}

impl LevelFigures {
    /// Of a chart that is switched off there is no series, no tile and so
    /// nothing that reads these: every figure is `None`.
    fn of(series: Option<&[Option<i64>]>) -> LevelFigures {
        let series = series.unwrap_or_default();
        LevelFigures {
            level: last_observed(series),
            growth: growth_per_period(series),
        }
    }

    fn figures(&self) -> (KpiValue<'_>, Option<&[Option<i64>; PERIOD_COUNT]>) {
        (KpiValue::Level(self.level), Some(&self.growth))
    }
}

impl KpiData {
    /// `downloads_gained` is [`crate::db::queries::dense_downloads_gained`]
    /// over the same window as `series`: each day's own gain, so the downloads
    /// badge is its sum. Not the growth of `downloads_total`, which follows
    /// GitHub's own sum and drops when a release leaves the repo; growth across
    /// that drop read as minus every download the release ever had.
    pub fn of(series: &ChartSeries, downloads_gained: &[Option<i64>]) -> KpiData {
        KpiData {
            // Levels stand at the newest reading; growth of a carried-forward
            // level over a window is its period delta.
            stars_level: last_observed(&series.stars),
            stars_growth: growth_per_period(&series.stars),
            // Rates sum over the window instead — "1.2K views in 30 days" —
            // and carry no second number: the sum already answers the period.
            views: per_period(&series.views_count, sum_observed),
            clones: per_period(&series.clones_count, sum_observed),
            downloads_level: last_observed(&series.downloads_total),
            downloads_delta: per_period(downloads_gained, sum_observed),
            downloads_removed: downloads_removed(&series.downloads_total, downloads_gained),
            pulls_level: last_observed(&series.pulls_total),
            pulls_delta: growth_per_period(&series.pulls_total),
            forks: LevelFigures::of(series.forks.as_deref()),
            watchers: LevelFigures::of(series.watchers.as_deref()),
            issues: LevelFigures::of(series.issues.as_deref()),
            prs: LevelFigures::of(series.prs.as_deref()),
        }
    }

    /// What a tile shows for `canvas_id`: its big value, and the per-period
    /// delta badge if the metric is a level rather than a rate.
    fn figures(&self, canvas_id: &str) -> (KpiValue<'_>, Option<&[Option<i64>; PERIOD_COUNT]>) {
        match canvas_id {
            "chart_views" => (KpiValue::PerPeriod(&self.views), None),
            "chart_clones" => (KpiValue::PerPeriod(&self.clones), None),
            "chart_downloads" => (
                KpiValue::Level(self.downloads_level),
                Some(&self.downloads_delta),
            ),
            "chart_pulls" => (KpiValue::Level(self.pulls_level), Some(&self.pulls_delta)),
            "chart_forks" => self.forks.figures(),
            "chart_watchers" => self.watchers.figures(),
            "chart_issues" => self.issues.figures(),
            "chart_prs" => self.prs.figures(),
            // `chart_stars`, and the arm the compiler wants: the callers pass
            // only ids from `cards()` and `more_cards()`.
            _ => (KpiValue::Level(self.stars_level), Some(&self.stars_growth)),
        }
    }
}

/// A tile's big value: a level is one static number, a rate is one number per
/// period with all but the selected one hidden.
#[derive(Clone, Copy)]
enum KpiValue<'a> {
    Level(Option<i64>),
    PerPeriod(&'a [Option<i64>; PERIOD_COUNT]),
}

/// The KPI tiles, the hero chart panels, the period selector, and the
/// `#chart-data` island.
///
/// One large chart at a time instead of a grid of small ones: the tiles carry
/// every metric's number, and clicking one swaps which metric the hero panel
/// plots (`selectKpi` in assets/app.js — an `aria-pressed` and `hidden` flip,
/// no request). The canvas ids are unchanged from the card era, so
/// `CHART_SPECS` and the analytics page keep working untouched.
///
/// The selector carries no htmx and no inline handler: `assets/app.js` binds
/// one delegated `change` listener to `[data-period-select]`, and the island
/// holds the repo's whole history, so `setPeriod` re-renders the charts
/// from data already in the page and rewrites the address bar itself. The
/// `name="days"` stays because the option values *are* the `days` allowlist and
/// a shared `?days=` URL still opens at that period — it just never gets
/// submitted anywhere.
///
/// With nothing observed there is no payload to zoom over, so the tiles, the
/// panels, the island and the selector all go: `setPeriod` would bail on every
/// change, and empty panes say less than one sentence does.
pub(super) fn charts_section(view: &RepoView) -> Html {
    let selected = view.payload.days;
    html! {
        section {
            div class="wp-section-head" {
                h2 { "Metrics" }
                @if view.payload.series.any_observed() {
                    (period_select(selected))
                }
            }
            @if let Some(default_id) = view.payload.series.default_canvas() {
                (kpi_row(view, default_id))
                (hero_charts(&view.payload.series, default_id))
                (downloads_note(&view.kpis.downloads_removed, default_id, selected))
                // Data only — the charts are built by app.js on
                // `DOMContentLoaded` from this island.
                (json_script("chart-data", view.payload))
            } @else {
                (empty_state("No metrics yet — charts appear after the first sync.", None))
            }
        }
    }
}

/// One tile per observed metric. Buttons, not links: a tile navigates
/// nowhere; it presses, and the pressed tile is the one whose hero panel is
/// showing.
///
/// Two groups, and a group with no tile in it is not rendered: the main
/// metrics, then a compact row for whichever optional ones are switched on.
/// Folding the second row into a closed `<details>` was rejected. It would hide
/// the figures as well as the charts, and a reader who does not want them has
/// a switch that removes them for good.
fn kpi_row(view: &RepoView, default_id: &str) -> Html {
    let series = &view.payload.series;
    html! {
        (kpi_group(view, "Metrics", "wp-kpis", &series.cards(), default_id))
        (kpi_group(view, "More metrics", "wp-kpis wp-kpis-more", &series.more_cards(), default_id))
    }
}

fn kpi_group(view: &RepoView, name: &str, class: &str, cards: &[Card], default_id: &str) -> Html {
    let (labels, series) = (&view.payload.labels, &view.payload.series);
    if !cards.iter().any(|&(_, _, observed)| observed) {
        return html! {};
    }
    html! {
        div class=(class) role="group" aria-label=(name) {
            @for &(title, canvas_id, observed) in cards {
                @if observed {
                    (kpi_tile(
                        title,
                        canvas_id,
                        view.kpis,
                        first_observed(labels, series.primary(canvas_id)),
                        view.payload.days,
                        canvas_id == default_id,
                    ))
                }
            }
        }
    }
}

/// Label, big value, and one muted line saying what the value covers.
///
/// A rate metric's value is itself per-period (the window's sum), rendered as
/// the leaderboard renders its cells: every period's figure in the markup,
/// all but the selected one hidden, so the numbers are correct with JS off
/// and a period change writes no text. A level metric's value is static, and
/// its line carries the per-period delta badge.
///
/// The caption is what stops a tile from being three kinds of number that
/// look alike: a level (103 stars), a window's sum (1188 views) and a window's
/// change (+18). It names the window ("in 30 days") or, at All, where the
/// series starts ("since Feb 12"). A window with nothing observed gets an
/// empty caption rather than one vouching for a dash.
///
/// Open issues and open PRs are backlogs, where more is neither good nor bad,
/// so [`neutral_delta_badge`] keeps their change in plain ink rather than in the
/// green and red the other tiles use.
fn kpi_tile(
    title: &str,
    canvas_id: &str,
    kpis: &KpiData,
    since: Option<&str>,
    days: i64,
    pressed: bool,
) -> Html {
    let (value, delta) = kpis.figures(canvas_id);
    // What the caption vouches for, per period: the delta on a level tile,
    // the value itself on a rate tile.
    let covered: &[Option<i64>; PERIOD_COUNT] = match (value, delta) {
        (_, Some(deltas)) => deltas,
        (KpiValue::PerPeriod(values), None) => values,
        (KpiValue::Level(_), None) => &[None; PERIOD_COUNT],
    };
    let badge = match canvas_id {
        "chart_issues" | "chart_prs" => neutral_delta_badge,
        _ => delta_badge,
    };
    html! {
        button type="button" class="wp-kpi" data-kpi-tile=(canvas_id) aria-pressed=(pressed) {
            span class="wp-kpi-label wp-muted wp-small" { (title) }
            strong class="wp-kpi-value" {
                @match value {
                    KpiValue::Level(level) => {
                        (figure(level))
                    }
                    KpiValue::PerPeriod(values) => {
                        @for ((period, _), value) in PERIODS.iter().zip(values) {
                            span data-period-value=(period) hidden[*period != days] {
                                (figure(*value))
                            }
                        }
                    }
                }
            }
            span class="wp-kpi-foot" {
                @if let Some(values) = delta {
                    (badge(values, days))
                }
                (kpi_caption(covered, since, days))
            }
        }
    }
}

/// One caption span per period, on the tile's `data-period-value` contract:
/// all but the selected one `hidden`, flipped by `updatePeriodValues`.
///
/// A window reads "in 30 days" only when its figure was observed. At All the
/// caption is the series' first observed day, because "all" over a repo
/// watched since February is not the same span as over one watched since
/// last week.
pub(in crate::routes::html) fn kpi_caption(
    figures: &[Option<i64>; PERIOD_COUNT],
    since: Option<&str>,
    days: i64,
) -> Html {
    html! {
        @for ((period, label), figure) in PERIODS.iter().zip(figures) {
            span data-period-value=(period) hidden[*period != days] class="wp-kpi-caption" {
                @if *period == ALL_DAYS {
                    @if let Some(first) = since {
                        "since " (date_stamp(first))
                    }
                } @else if figure.is_some() {
                    "in " (label)
                }
            }
        }
    }
}

/// One full-width panel per observed metric, hidden except the default —
/// `selectKpi` flips which. The panel, not the canvas, carries the `hidden`:
/// Chart.js sizes a canvas from its parent, and a hidden parent is one it
/// re-measures on reveal.
fn hero_charts(series: &ChartSeries, default_id: &str) -> Html {
    html! {
        @for (title, canvas_id, _) in series.observed_cards() {
            div class="wp-hero-chart" data-kpi-panel=(canvas_id) hidden[canvas_id != default_id] {
                canvas id=(canvas_id) role="img" aria-label=(format!("{title} over time")) {}
            }
        }
    }
}

/// Why the Downloads line fell while its growth badge rose, for each period in
/// which it did. Nothing at all for a repo whose total never fell.
///
/// Both numbers are right: the total is GitHub's own and drops when a release
/// is removed, while growth counts only downloads gained. Side by side they
/// read as a contradiction. "Release files", because removing one file from a
/// release lowers the total as much as removing the release.
///
/// Its own panel under the chart's, on the same `data-kpi-panel` contract, so
/// `selectKpi` shows and hides the two together. Not inside the chart's panel:
/// Chart.js sizes its canvas to that box.
fn downloads_note(removed: &[Option<i64>; PERIOD_COUNT], default_id: &str, days: i64) -> Html {
    const PANEL: &str = "chart_downloads";
    html! {
        @if removed.iter().any(Option::is_some) {
            div data-kpi-panel=(PANEL) hidden[default_id != PANEL] {
                @for ((period, _), removed) in PERIODS.iter().zip(removed) {
                    @if let Some(n) = removed {
                        p class="wp-chart-note wp-muted wp-small"
                            data-period-value=(period) hidden[*period != days] {
                            "Removed release files took " (grouped(*n)) " "
                            (plural(*n, "download", "downloads"))
                            " off this total. Growth counts only downloads gained, so it did not fall with them."
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ChartPayload;
    use super::super::testing::{at, params};
    use super::*;
    use crate::types::RepoOverview;
    use chrono_tz::Tz;

    /// A payload whose stars series is `observed`, everything else a gap.
    fn payload(days: i64, observed: Option<i64>) -> ChartPayload {
        ChartPayload {
            days,
            labels: vec!["2026-08-17".to_owned()],
            series: ChartSeries {
                stars: vec![observed],
                views_count: vec![None],
                views_uniques: vec![None],
                clones_count: vec![None],
                clones_uniques: vec![None],
                downloads_total: vec![None],
                pulls_total: vec![None],
                forks: Some(vec![None]),
                watchers: Some(vec![None]),
                issues: Some(vec![None]),
                prs: Some(vec![None]),
            },
        }
    }

    fn chart_view<'a>(
        payload: &'a ChartPayload,
        kpis: &'a KpiData,
        repo: &'a RepoOverview,
    ) -> RepoView<'a> {
        RepoView {
            repo,
            payload,
            kpis,
            referrers: &[],
            paths: &[],
            events: &[],
            kinds: &[],
            repos: &[],
            github_url: None,
            popular: params(),
            tz: Tz::UTC,
        }
    }

    fn repo() -> RepoOverview {
        RepoOverview {
            repo_id: 1,
            name: "octo/x".into(),
            ..RepoOverview::default()
        }
    }

    #[test]
    fn the_section_ships_data_only_and_the_selector_is_client_side() {
        let payload = payload(7, Some(3));
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        // The payload island is the only script here: no executable inline
        // script, so nothing has to be guarded against app.js being deferred.
        assert!(
            out.contains(r#"<script type="application/json" id="chart-data">"#),
            "out was {out}"
        );
        assert!(!out.contains("<script>"), "out was {out}");
        assert!(!out.contains("watchpost."), "out was {out}");
        // The period selector zooms in the browser: no htmx, no inline handler
        // — app.js binds one delegated listener to the data attribute — and the
        // option the payload names is the selected one.
        assert!(
            out.contains(r#"<select id="wp-period" name="days" data-period-select>"#),
            "out was {out}"
        );
        assert!(!out.contains("onchange"), "out was {out}");
        assert!(!out.contains("hx-"), "out was {out}");
        assert!(
            out.contains(r#"<option value="7" selected>"#),
            "out was {out}"
        );
    }

    /// One tile per observed metric, none for an unobserved one, and the
    /// first observed tile — Stars, in render order — is the pressed default.
    #[test]
    fn kpi_tiles_render_for_observed_metrics_only() {
        let mut payload = payload(-1, Some(3));
        payload.series.views_count = vec![Some(2)];
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        assert!(
            out.contains(r#"data-kpi-tile="chart_stars" aria-pressed="true""#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"data-kpi-tile="chart_views" aria-pressed="false""#),
            "out was {out}"
        );
        // Tiles are buttons, not links: they navigate nowhere.
        assert_eq!(
            out.matches(r#"<button type="button" class="wp-kpi""#)
                .count(),
            2,
            "out was {out}"
        );
        for id in ["chart_clones", "chart_downloads", "chart_pulls"] {
            assert!(!out.contains(id), "{id} must not render: {out}");
        }
    }

    /// A per-period tile value ships every period's figure, all but the
    /// selected one hidden — the leaderboard's `data-period-value` contract,
    /// flipped by the same `updatePeriodValues`.
    #[test]
    fn kpi_values_ship_every_period_and_show_one() {
        let mut payload = payload(30, Some(3));
        payload.series.views_count = vec![Some(2)];
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        // Views value: one span per period. Stars adds a delta badge, which
        // carries no "All" span, so one fewer. Each tile then adds one
        // caption per period. The total pins all four present.
        assert_eq!(
            out.matches("data-period-value").count(),
            4 * PERIOD_COUNT - 1,
            "out was {out}"
        );
        assert!(
            out.contains(r#"<span data-period-value="30">"#),
            "out was {out}"
        );
        // The unselected periods are hidden, the selected one is not: the
        // views value, the stars delta and both captions.
        assert_eq!(
            out.matches(r#"data-period-value="7" hidden"#).count(),
            4,
            "out was {out}"
        );
        assert!(
            !out.contains(r#"data-period-value="30" hidden"#),
            "out was {out}"
        );
    }

    /// A tile says what its figure covers: the window it was taken over or,
    /// at All, where the series starts. One caption per period ships, all
    /// but the selected one hidden, so a period change writes no text.
    #[test]
    fn kpi_captions_ship_every_period_and_show_the_selected_one() {
        let mut payload = payload(30, Some(3));
        payload.series.views_count = vec![Some(2)];
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();

        assert_eq!(
            out.matches(r#"class="wp-kpi-caption""#).count(),
            2 * PERIOD_COUNT,
            "out was {out}"
        );
        assert_eq!(
            out.matches(r#"<span data-period-value="30" class="wp-kpi-caption">in 30 days</span>"#)
                .count(),
            2,
            "out was {out}"
        );
        assert_eq!(
            out.matches(
                r#"<span data-period-value="7" hidden class="wp-kpi-caption">in 7 days</span>"#
            )
            .count(),
            2,
            "out was {out}"
        );
        assert_eq!(
            out.matches(
                r#"<span data-period-value="365" hidden class="wp-kpi-caption">in 1 year</span>"#
            )
            .count(),
            2,
            "out was {out}"
        );
        assert_eq!(
            out.matches(r#"<span data-period-value="-1" hidden class="wp-kpi-caption">since <time datetime="2026-08-17">"#)
                .count(),
            2,
            "out was {out}"
        );
        // The delta and its caption share one line under the value.
        assert!(
            out.contains(r#"<span class="wp-kpi-foot"><span class="wp-kpi-delta">"#),
            "out was {out}"
        );
    }

    /// A window nobody observed gets no caption, never a confident "+0 in 7
    /// days": the badge's dash is the whole answer.
    #[test]
    fn a_window_with_nothing_observed_gets_no_caption() {
        let mut payload = payload(7, Some(3));
        payload.labels = (1..=10).map(|day| format!("2026-08-{day:02}")).collect();
        payload.series = ChartSeries {
            stars: std::iter::once(Some(3))
                .chain(std::iter::repeat_n(None, 9))
                .collect(),
            views_count: vec![None; 10],
            views_uniques: vec![None; 10],
            clones_count: vec![None; 10],
            clones_uniques: vec![None; 10],
            downloads_total: vec![None; 10],
            pulls_total: vec![None; 10],
            forks: None,
            watchers: None,
            issues: None,
            prs: None,
        };
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();

        assert!(
            out.contains(r#"<span data-period-value="7" class="wp-kpi-caption"></span>"#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<span data-period-value="7" class="wp-delta wp-muted">—</span>"#),
            "out was {out}"
        );
        assert!(!out.contains("+0"), "out was {out}");
        // Over All the series was observed, so it says since when.
        assert!(
            out.contains(r#"since <time datetime="2026-08-01">"#),
            "out was {out}"
        );
    }

    /// Delta badges carry their sign as text and their direction as a class,
    /// baked server-side so a `hidden` flip recolours correctly.
    #[test]
    fn kpi_deltas_sign_with_class_and_glyph() {
        // A real window, not "All": "All" carries no badge at all, and a
        // two-day series makes every window's growth the same 40.
        let mut payload = payload(7, Some(3));
        payload.labels = vec!["2026-08-16".into(), "2026-08-17".into()];
        payload.series.stars = vec![Some(100), Some(140)];
        payload.series.views_count = vec![None, None];
        payload.series.views_uniques = vec![None, None];
        payload.series.clones_count = vec![None, None];
        payload.series.clones_uniques = vec![None, None];
        payload.series.downloads_total = vec![None, None];
        payload.series.pulls_total = vec![Some(9), Some(7)];
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        // Stars grew by 40 over the whole window...
        assert!(
            out.contains(r#"class="wp-delta wp-delta-up">+40<"#),
            "out was {out}"
        );
        // ...pulls fell by two, spelled with U+2212, not a hyphen.
        assert!(
            out.contains(r#"class="wp-delta wp-delta-down">−2<"#),
            "out was {out}"
        );
    }

    /// Hero panels exist for every observed metric, hidden except the default;
    /// the canvas ids are unchanged so `CHART_SPECS` keeps finding them.
    #[test]
    fn hero_panels_hide_all_but_the_default() {
        let mut payload = payload(-1, Some(3));
        payload.series.views_count = vec![Some(2)];
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        assert!(
            out.contains(r#"<div class="wp-hero-chart" data-kpi-panel="chart_stars">"#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<div class="wp-hero-chart" data-kpi-panel="chart_views" hidden>"#),
            "out was {out}"
        );
        assert!(
            out.contains(
                r#"<canvas id="chart_stars" role="img" aria-label="Stars over time"></canvas>"#
            ),
            "out was {out}"
        );
    }

    #[test]
    fn each_canvas_is_a_named_graphic() {
        // A bare <canvas> is an unnamed element with no role: without these two
        // attributes a screenreader announces nothing for a whole panel.
        // Every series observed, so every card renders its canvas.
        let mut payload = payload(-1, Some(3));
        payload.series.views_count = vec![Some(1)];
        payload.series.clones_count = vec![Some(1)];
        payload.series.downloads_total = vec![Some(1)];
        payload.series.pulls_total = vec![Some(1)];
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        assert_eq!(out.matches(r#"role="img""#).count(), 5, "out was {out}");
        assert!(
            out.contains(
                r#"<canvas id="chart_stars" role="img" aria-label="Stars over time"></canvas>"#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(r#"aria-label="Downloads over time""#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"aria-label="Container pulls over time""#),
            "out was {out}"
        );
    }

    /// The note ships for the periods in which the total fell, on the period
    /// and panel contracts the client already flips.
    #[test]
    fn a_fall_in_downloads_is_explained_only_in_the_periods_that_hold_it() {
        let mut payload = payload(30, Some(3));
        payload.series.downloads_total = vec![Some(1612); 40];
        payload.series.downloads_total[25..].fill(Some(12));
        let mut kpis = KpiData::of(&payload.series, &[Some(0); 40]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        assert!(
            out.contains(
                r#"<div data-kpi-panel="chart_downloads" hidden><p class="wp-chart-note wp-muted wp-small" data-period-value="30">Removed release files took 1,600 downloads off this total."#
            ),
            "out was {out}"
        );
        assert!(
            !out.contains(r#"<p class="wp-chart-note wp-muted wp-small" data-period-value="7""#),
            "out was {out}"
        );
        assert_eq!(out.matches("wp-chart-note").count(), 4, "out was {out}");

        kpis.downloads_removed = [None; PERIOD_COUNT];
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        assert!(!out.contains("wp-chart-note"), "out was {out}");
    }

    /// A card whose series was never observed is not rendered: a blank
    /// axis-less pane says nothing.
    #[test]
    fn a_card_with_nothing_observed_is_not_rendered() {
        let payload = payload(-1, Some(3));
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        assert!(out.contains("chart_stars"), "out was {out}");
        for canvas in [
            "chart_views",
            "chart_clones",
            "chart_downloads",
            "chart_pulls",
        ] {
            assert!(!out.contains(canvas), "{canvas} must be hidden: {out}");
        }
    }

    /// Four more headline tiles would bury the main ones, so the optional
    /// metrics sit in a group of their own after them.
    #[test]
    fn the_optional_metrics_get_a_row_of_their_own_after_the_main_one() {
        let mut payload = payload(-1, Some(3));
        payload.series.forks = Some(vec![Some(4)]);
        payload.series.issues = Some(vec![Some(0)]);
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();

        let more = at(
            &out,
            r#"<div class="wp-kpis wp-kpis-more" role="group" aria-label="More metrics">"#,
        );
        assert!(at(&out, r#"data-kpi-tile="chart_stars""#) < more, "{out}");
        assert!(at(&out, r#"data-kpi-tile="chart_forks""#) > more, "{out}");
        assert!(
            out.contains(r#"<canvas id="chart_forks" role="img" aria-label="Forks over time">"#),
            "{out}"
        );
        // An observed zero is a reading and gets its tile; nothing observed
        // gets none.
        assert!(
            out.contains(
                r#"<span class="wp-kpi-label wp-muted wp-small">Open issues</span><strong class="wp-kpi-value">0</strong>"#
            ),
            "{out}"
        );
        assert!(!out.contains("chart_watchers"), "{out}");
        assert!(!out.contains("chart_prs"), "{out}");
    }

    /// With every optional chart off there is no second row, not an empty one,
    /// and the island does not name them.
    #[test]
    fn switched_off_charts_leave_no_trace_in_the_section() {
        let mut payload = payload(-1, Some(3));
        payload.series.forks = None;
        payload.series.watchers = None;
        payload.series.issues = None;
        payload.series.prs = None;
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();

        for trace in ["wp-kpis-more", "forks", "watchers", "issues", "prs"] {
            assert!(!out.contains(trace), "{trace}: {out}");
        }
        assert!(out.contains("chart_stars"), "{out}");
    }

    /// More open issues is not good news, so those tiles opt out of the green
    /// and red; forks and watchers keep them.
    #[test]
    fn open_issues_and_prs_change_in_neutral_ink() {
        let mut payload = payload(7, Some(3));
        payload.series.forks = Some(vec![Some(4), Some(6)]);
        payload.series.watchers = Some(vec![Some(6), Some(4)]);
        payload.series.issues = Some(vec![Some(4), Some(6)]);
        payload.series.prs = Some(vec![Some(6), Some(4)]);
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();
        for (id, badge) in [
            ("chart_forks", r#"class="wp-delta wp-delta-up">+2<"#),
            ("chart_watchers", r#"class="wp-delta wp-delta-down">−2<"#),
            ("chart_issues", r#"class="wp-delta">+2<"#),
            ("chart_prs", r#"class="wp-delta">−2<"#),
        ] {
            let tile = out
                .split("<button")
                .find(|tile| tile.contains(&format!(r#"data-kpi-tile="{id}""#)))
                .expect("a tile for the metric");
            assert!(tile.contains(badge), "{id}: {tile}");
        }
    }

    #[test]
    fn nothing_observed_replaces_the_charts_with_an_empty_state() {
        // Every series null end to end: four blank panes and a zoom control
        // over nothing are furniture, and `setPeriod` bails without a payload.
        let payload = payload(-1, None);
        let kpis = KpiData::of(&payload.series, &[]);
        let repo = repo();
        let out = charts_section(&chart_view(&payload, &kpis, &repo)).into_string();

        assert!(
            out.contains("No metrics yet — charts appear after the first sync."),
            "out was {out}"
        );
        assert!(!out.contains("chart-data"), "out was {out}");
        assert!(!out.contains("wp-period"), "out was {out}");
        assert!(!out.contains("<script"), "out was {out}");
        assert!(!out.contains("<canvas"), "out was {out}");
        // No tiles either: a KPI row of em dashes is furniture.
        assert!(!out.contains("wp-kpi"), "out was {out}");
        // The section still says what it would have shown.
        assert!(out.contains("<h2>Metrics</h2>"), "out was {out}");
    }
}
