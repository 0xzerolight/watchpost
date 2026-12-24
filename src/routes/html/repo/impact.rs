//! The "did it work" figures of one event, and the line that prints them.

use maud::{Html, html};

use crate::routes::html::{grouped, plural, signed};
use crate::types::{Event, EventSource};

/// How many days each side of an event its impact line compares.
const IMPACT_DAYS: usize = 7;

/// The fewest observed days a window needs before its rate means anything:
/// one day is an anecdote.
const IMPACT_MIN_OBSERVED: usize = 2;

/// The fewest views a day before an event, as printed, that its impact line
/// puts a percentage on. See [`impact_line`].
const IMPACT_MIN_RATE: i64 = 3;

/// The two dense series an impact line reads, with their day keys.
///
/// Borrowed: the page lends its chart payload, and a mutation response lends
/// the section data it already loaded. The last slot is today, which is where
/// `dense_series` ends every series.
#[derive(Debug, Clone, Copy)]
pub struct ImpactSeries<'a> {
    pub labels: &'a [String],
    pub views: &'a [Option<i64>],
    pub stars: &'a [Option<i64>],
}

/// Views and stars around one event: the week before it against the days
/// from it to yesterday.
#[derive(Debug, Clone, PartialEq)]
pub struct EventImpact {
    /// Views per observed day over the [`IMPACT_DAYS`] complete days before
    /// the event.
    pub views_before: f64,
    /// Views per observed day from the event's own day to yesterday.
    pub views_after: f64,
    /// How far the star level moved across each window, when both ends were
    /// read.
    pub stars_before: Option<i64>,
    pub stars_after: Option<i64>,
    /// Calendar days the after-window spans so far; [`IMPACT_DAYS`] once it
    /// is complete.
    pub after_days: usize,
    /// What else falls inside either window, so the change is not this
    /// event's alone.
    pub overlaps: Option<Overlap>,
}

/// The kind of neighbour an impact line admits to. A release GitHub reported
/// is named apart from an event the user logged: in a repo that releases every
/// week nearly every line has one, and a flat "overlaps another event" on all
/// of them would hide the few that share their week with another post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlap {
    Event,
    Release,
}

/// Did the event move views and stars?
///
/// The rate is views per *observed* day. A gap is unknown traffic, not zero
/// traffic, so it shrinks the denominator rather than dragging the rate down.
/// The analytics table's views change refuses any gap instead
/// ([`crate::series::per_period_vs_previous`]), because it compares two equal
/// spans. Here the after-window is still filling and is shorter than the
/// before-window by design, so only a rate compares them fairly. Today's
/// bucket is still filling and is left out, so the after-window runs from the
/// event's day to yesterday, at most [`IMPACT_DAYS`] days.
/// Uniques are not used: a day's uniques cannot be added to the next day's.
/// Stars are a carried-forward level, so their change is a difference of two
/// readings, never a sum.
///
/// `None` when the event's day is not in the series or is today, or when
/// either window has fewer than [`IMPACT_MIN_OBSERVED`] observed days. A rate
/// off one reading would be presented as a trend.
pub fn event_impact(series: ImpactSeries, event: &Event, events: &[Event]) -> Option<EventImpact> {
    let labels = series.labels;
    let yesterday = labels.len().checked_sub(2)?;
    let day = labels.iter().position(|label| *label == event.date)?;
    if day > yesterday {
        return None;
    }
    let start = day.saturating_sub(IMPACT_DAYS);
    let end = (day + IMPACT_DAYS - 1).min(yesterday);
    let views_before = per_observed_day(series.views.get(start..day)?)?;
    let views_after = per_observed_day(series.views.get(day..=end)?)?;
    // Two observed days before the event mean `day >= 2`, so `day - 1` is safe.
    let window = labels[start].as_str()..=labels[end].as_str();
    let shares_window = |source| {
        events.iter().any(|other| {
            other.source == source
                && (other.source, other.id) != (event.source, event.id)
                && window.contains(&other.date.as_str())
        })
    };
    Some(EventImpact {
        views_before,
        views_after,
        stars_before: level_change(series.stars, start, day - 1),
        stars_after: level_change(series.stars, day, end),
        after_days: end - day + 1,
        overlaps: if shares_window(EventSource::Owner) {
            Some(Overlap::Event)
        } else if shares_window(EventSource::GitHub) {
            Some(Overlap::Release)
        } else {
            None
        },
    })
}

/// The sum over the observed days divided by how many there were. `None`
/// under [`IMPACT_MIN_OBSERVED`].
fn per_observed_day(window: &[Option<i64>]) -> Option<f64> {
    let observed: Vec<i64> = window.iter().flatten().copied().collect();
    if observed.len() < IMPACT_MIN_OBSERVED {
        return None;
    }
    Some(observed.iter().sum::<i64>() as f64 / observed.len() as f64)
}

/// How far a carried-forward level moved across `start..=end`: its reading
/// at the close minus the level that stood just before the window opened (the
/// window's own first day when it opens the series). `None` when either end
/// was never read.
fn level_change(levels: &[Option<i64>], start: usize, end: usize) -> Option<i64> {
    let open = levels.get(start.saturating_sub(1)).copied().flatten()?;
    let close = levels.get(end).copied().flatten()?;
    Some(close - open)
}

/// The impact as one muted line under the event's title, for example
/// "Views/day 38 → 89 (+134%) · stars ±0 → +6 (2 days so far)".
///
/// The percentage is worked out from the two rounded rates printed beside it,
/// so the line always agrees with itself. Working it out from the unrounded
/// rates was rejected: 1.5 against 2.1 views a day printed "2 → 2 (+43%)".
/// It is left out below [`IMPACT_MIN_RATE`] views a day before the event: a
/// change from nothing has no ratio, and off one or two views a day a single
/// visitor swings it by half or more, which is noise rather than news.
pub(super) fn impact_line(impact: &EventImpact) -> Html {
    let before = impact.views_before.round() as i64;
    let after = impact.views_after.round() as i64;
    let percent = (before >= IMPACT_MIN_RATE)
        .then(|| ((after - before) as f64 * 100.0 / before as f64).round() as i64);
    let stars = impact.stars_before.zip(impact.stars_after);
    html! {
        div class="wp-impact wp-muted wp-small" {
            "Views/day " (grouped(before))
            " → " (grouped(after))
            @if let Some(percent) = percent {
                " (" (signed(percent)) "%)"
            }
            @if let Some((before, after)) = stars {
                " · stars " (signed(before)) " → " (signed(after))
            }
            @if impact.after_days < IMPACT_DAYS {
                " (" (impact.after_days) " "
                (plural(impact.after_days as i64, "day", "days")) " so far)"
            }
            @match impact.overlaps {
                Some(Overlap::Event) => " (overlaps another event)",
                Some(Overlap::Release) => " (overlaps a release)",
                None => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{dated, from_github};
    use super::*;
    use crate::timeline::merge;
    use crate::types::Release;

    /// Sep 1 to Sep `len`; the last day is "today".
    fn september(len: u32) -> Vec<String> {
        (1..=len).map(|day| format!("2026-09-{day:02}")).collect()
    }

    /// `len` slots, `None` except on the given days of September.
    fn views_on(len: usize, days: &[(usize, i64)]) -> Vec<Option<i64>> {
        let mut out = vec![None; len];
        for &(day, count) in days {
            out[day - 1] = Some(count);
        }
        out
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn impact_divides_by_observed_days_never_counting_a_gap_as_zero() {
        let labels = september(20);
        // Two readings in the week before Sep 10, two in the week from it.
        let views = views_on(20, &[(4, 10), (7, 20), (10, 30), (12, 50)]);
        // Stars flat at 5, then 9 from Sep 12.
        let stars: Vec<Option<i64>> = (1..=20)
            .map(|day| Some(if day >= 12 { 9 } else { 5 }))
            .collect();
        let event = dated(1, "2026-09-10");
        let series = ImpactSeries {
            labels: &labels,
            views: &views,
            stars: &stars,
        };
        let impact = event_impact(series, &event, std::slice::from_ref(&event))
            .expect("both windows observed");
        // 30 over two observed days, not over seven.
        assert!(close(impact.views_before, 15.0), "{impact:?}");
        assert!(close(impact.views_after, 40.0), "{impact:?}");
        assert_eq!(impact.stars_before, Some(0));
        assert_eq!(impact.stars_after, Some(4));
        assert_eq!(impact.after_days, 7);
        assert_eq!(impact.overlaps, None);
    }

    /// v1.2.0 came out at 23:30 UTC on Sep 9 and was logged at once in Tokyo,
    /// where it was Sep 10 already.
    #[test]
    fn a_release_logged_on_the_readers_own_day_does_not_overlap_itself() {
        let mut release = Release {
            id: 7,
            tag: "v1.2.0".into(),
            name: None,
            url: Some("https://github.com/o/r/releases/tag/v1.2.0".into()),
            date: "2026-09-09".into(),
            prerelease: false,
        };
        let mut typed = dated(1, "2026-09-10");
        typed.kind = Some("release".into());
        typed.title = "Released v1.2.0".into();
        typed.url = release.url.clone();
        let labels = september(20);
        let views = views_on(20, &[(4, 10), (7, 20), (10, 30), (12, 50)]);
        let series = ImpactSeries {
            labels: &labels,
            views: &views,
            stars: &[],
        };
        let overlaps = |release: &Release| {
            let events = merge(1, vec![typed.clone()], std::slice::from_ref(release));
            let impact = event_impact(series, &typed, &events).expect("both windows observed");
            (events.len(), impact.overlaps)
        };
        assert_eq!(overlaps(&release), (1, None));
        // Another release in the same week still counts.
        release.tag = "v1.1.9".into();
        release.url = None;
        assert_eq!(overlaps(&release), (2, Some(Overlap::Release)));
    }

    #[test]
    fn fewer_than_two_observed_days_in_either_window_has_no_impact() {
        let labels = september(20);
        let stars = vec![Some(1); 20];
        let event = dated(1, "2026-09-10");
        let one_before = views_on(20, &[(4, 10), (10, 30), (12, 50)]);
        let one_after = views_on(20, &[(4, 10), (7, 20), (10, 30)]);
        for views in [one_before, one_after] {
            let series = ImpactSeries {
                labels: &labels,
                views: &views,
                stars: &stars,
            };
            assert_eq!(event_impact(series, &event, &[]), None);
        }
        // An event the series does not cover has none, and nor does one dated
        // today, whose after-window has not started.
        let views = views_on(20, &[(4, 10), (7, 20), (10, 30), (12, 50)]);
        let series = ImpactSeries {
            labels: &labels,
            views: &views,
            stars: &stars,
        };
        assert_eq!(event_impact(series, &dated(2, "2026-08-30"), &[]), None);
        assert_eq!(event_impact(series, &dated(3, "2026-09-20"), &[]), None);
    }

    #[test]
    fn today_is_left_out_of_the_after_window() {
        let labels = september(20);
        // Sep 20 is today, still filling: its count must not land anywhere.
        let views = views_on(20, &[(13, 10), (15, 10), (18, 20), (19, 40), (20, 1000)]);
        let stars = vec![Some(1); 20];
        let series = ImpactSeries {
            labels: &labels,
            views: &views,
            stars: &stars,
        };
        let impact = event_impact(series, &dated(1, "2026-09-18"), &[]).expect("observed");
        assert!(close(impact.views_after, 30.0), "{impact:?}");
        assert_eq!(impact.after_days, 2);
    }

    #[test]
    fn an_event_inside_either_window_is_flagged_as_overlapping() {
        let labels = september(20);
        let views = views_on(20, &[(4, 10), (7, 20), (10, 30), (12, 50)]);
        let stars = vec![Some(1); 20];
        let series = ImpactSeries {
            labels: &labels,
            views: &views,
            stars: &stars,
        };
        let event = dated(1, "2026-09-10");
        for (other, overlaps) in [
            ("2026-09-05", Some(Overlap::Event)),
            ("2026-09-14", Some(Overlap::Event)),
            ("2026-09-01", None),
        ] {
            let events = [event.clone(), dated(2, other)];
            let impact = event_impact(series, &event, &events).expect("observed");
            assert_eq!(impact.overlaps, overlaps, "{other}");
        }

        // A release is named as one, unless the user's own event is there too.
        // Its id comes from GitHub, so it can equal the event's.
        let release = from_github(1, "2026-09-05");
        let mut events = vec![event.clone(), release];
        let impact = event_impact(series, &event, &events).expect("observed");
        assert_eq!(impact.overlaps, Some(Overlap::Release));
        assert!(
            impact_line(&impact)
                .into_string()
                .contains("(overlaps a release)")
        );
        events.push(dated(2, "2026-09-14"));
        let impact = event_impact(series, &event, &events).expect("observed");
        assert_eq!(impact.overlaps, Some(Overlap::Event));
    }

    #[test]
    fn a_zero_before_rate_prints_no_ratio() {
        let impact = EventImpact {
            views_before: 0.0,
            views_after: 30.0,
            stars_before: None,
            stars_after: None,
            after_days: 7,
            overlaps: None,
        };
        let out = impact_line(&impact).into_string();
        assert!(out.contains("Views/day 0 → 30</div>"), "{out}");
        assert!(!out.contains('%'), "{out}");
        assert!(!out.contains("inf"), "{out}");
        assert!(!out.contains("NaN"), "{out}");
    }

    /// The percentage is worked out from the two figures it sits beside, and
    /// only once the before-rate is a few views a day, so the line can never
    /// read "1 → 1 (+17%)" or put four digits on a single visitor.
    #[test]
    fn the_percentage_agrees_with_the_rounded_rates_beside_it() {
        let line = |before: f64, after: f64| {
            impact_line(&EventImpact {
                views_before: before,
                views_after: after,
                stars_before: None,
                stars_after: None,
                after_days: 7,
                overlaps: None,
            })
            .into_string()
        };
        for (before, after, expected) in [
            (0.5, 30.0, "Views/day 1 → 30</div>"),
            (0.6, 0.7, "Views/day 1 → 1</div>"),
            (1.5, 15.0 / 7.0, "Views/day 2 → 2</div>"),
            (1.0, 30.0, "Views/day 1 → 30</div>"),
            (3.4, 1.0, "Views/day 3 → 1 (−67%)</div>"),
            (2.5, 2.6, "Views/day 3 → 3 (±0%)</div>"),
        ] {
            let out = line(before, after);
            assert!(out.ends_with(expected), "{before} → {after}: {out}");
        }
    }

    #[test]
    fn the_impact_line_reads_as_one_sentence() {
        let impact = EventImpact {
            views_before: 263.0 / 7.0,
            views_after: 88.5,
            stars_before: Some(0),
            stars_after: Some(6),
            after_days: 2,
            overlaps: Some(Overlap::Event),
        };
        assert_eq!(
            impact_line(&impact).into_string(),
            concat!(
                r#"<div class="wp-impact wp-muted wp-small">"#,
                "Views/day 38 → 89 (+134%) · stars ±0 → +6 (2 days so far) (overlaps another event)",
                "</div>"
            )
        );
    }
}
