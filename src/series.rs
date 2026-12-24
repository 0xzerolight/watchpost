//! Figures derived from dense per-day series.
//!
//! Shared by the analytics page (portfolio totals, leaderboard columns) and
//! the repo page (KPI tiles). Everything here consumes the output of
//! [`crate::db::queries::dense_series`] and friends, and keeps that module's
//! discipline: `None` is a day nobody observed, never a zero.

use crate::routes::html::{PERIOD_COUNT, PERIODS};

/// Add one repo's dense series into the running portfolio total, in place.
///
/// A `None` contributes nothing rather than a zero: a day nobody observed is
/// unknown, and a repo watchpost had not started watching yet must not drag the
/// portfolio's total down to a level it never held. A repo's first observed day
/// is therefore a genuine step up in the total, which is the same thing
/// [`crate::db::queries::dense_downloads_total`] does when an asset first
/// appears.
pub fn add_into(total: &mut [Option<i64>], part: impl Iterator<Item = Option<i64>>) {
    for (slot, value) in total.iter_mut().zip(part) {
        if let Some(value) = value {
            *slot = Some(slot.unwrap_or(0) + value);
        }
    }
}

/// One figure per entry of [`PERIODS`], in that order, from the whole-history
/// series `values`.
///
/// The tail slices are the same ones `tail()` in assets/app.js takes to zoom a
/// chart, which is what keeps "last 30 days" in the table and the 30-day view of
/// the chart above it describing the same thirty days.
pub fn per_period(
    values: &[Option<i64>],
    figure: impl Fn(&[Option<i64>]) -> Option<i64>,
) -> [Option<i64>; PERIOD_COUNT] {
    PERIODS.map(|(days, _)| figure(&values[window_start(values.len(), days)..]))
}

/// Where the last `days` slots of a `len`-day series begin. "All", the one
/// negative entry of [`PERIODS`], begins at the first.
fn window_start(len: usize, days: i64) -> usize {
    match usize::try_from(days) {
        Ok(days) => len.saturating_sub(days),
        Err(_) => 0,
    }
}

/// [`growth`] over each entry of [`PERIODS`], in that order.
///
/// Not [`per_period`] with a figure: that hands over the window alone, and
/// growth is measured from the level that stood just before it.
pub fn growth_per_period(values: &[Option<i64>]) -> [Option<i64>; PERIOD_COUNT] {
    PERIODS.map(|(days, _)| growth(values, window_start(values.len(), days)))
}

/// How far a carried-forward level moved over the days from slot `from` to the
/// end of `values`: its last value minus the level that stood just before
/// `from`, so seven days of growth hold seven days of movement.
///
/// Anchoring on the window's own first slot was the rejected alternative. That
/// slot is the level at the *end* of its day, so the day's own movement was
/// dropped: stars gained six days ago were missing from the 7-day growth while
/// the feed listed them.
///
/// With no reading before the window, the first *observed* value inside it is
/// the base. "Not observed" is not a level of zero: counting from zero would
/// report the entire star count of a repo watchpost started watching halfway
/// through as growth, the fiction [`crate::db::queries::recent_changes`]
/// refuses when it drops a first observation. Either way the figure is a
/// difference between two real readings; here it is simply measured over a
/// shorter span than the column heading names, which is the honest answer when
/// a shorter span is all there is.
///
/// `None` when nothing in the window was observed at all — an empty cell, not a
/// confident zero.
pub fn growth(values: &[Option<i64>], from: usize) -> Option<i64> {
    let (before, window) = values.split_at(from);
    let last = last_observed(window)?;
    // The series is carried forward, so its last slot before the window is
    // empty only when nothing had been read by then.
    let base = before
        .last()
        .copied()
        .flatten()
        .or_else(|| window.iter().find_map(|value| *value))?;
    Some(last - base)
}

/// How many downloads left the total with files GitHub no longer lists, over
/// each entry of [`PERIODS`]; `None` where the total never fell. `levels` is
/// [`crate::db::queries::dense_downloads_total`] and `gained`
/// [`crate::db::queries::dense_downloads_gained`] over the same days.
///
/// The total drops when a release leaves and growth never subtracts, so a
/// growth badge can exceed the whole movement of the line beside it. This is
/// the difference: what a day's total should have come to, given the day before
/// and the day's own gains, less what it did come to.
///
/// Worked out day by day rather than once across the window. An old asset's
/// first reading raises the total without being a gain, and across a window
/// that would cancel out part of a removal on another day. `None` on a period
/// whose total only rose, even if something small left in it: the line and the
/// badge then point the same way, and there is no fall to explain.
pub fn downloads_removed(
    levels: &[Option<i64>],
    gained: &[Option<i64>],
) -> [Option<i64>; PERIOD_COUNT] {
    // (fell, removed) for the step into each slot but the first, which has
    // nothing before it.
    let steps: Vec<(bool, i64)> = levels
        .windows(2)
        .zip(gained.iter().skip(1))
        .map(|(pair, gained)| match (pair[0], pair[1], gained) {
            (Some(before), Some(after), Some(gained)) => {
                (after < before, (before + gained - after).max(0))
            }
            _ => (false, 0),
        })
        .collect();
    PERIODS.map(|(days, _)| {
        let window = &steps[window_start(steps.len(), days)..];
        window
            .iter()
            .any(|(fell, _)| *fell)
            .then(|| window.iter().map(|(_, removed)| removed).sum())
    })
}

/// A rate series summed over the window, `None` only when nothing in it was
/// observed — the same distinction `agg`'s "sum" mode keeps client-side.
pub fn sum_observed(values: &[Option<i64>]) -> Option<i64> {
    values.iter().flatten().copied().reduce(|a, b| a + b)
}

/// The newest observed value — the level a carried-forward series stands at
/// today. `None` when the series was never observed at all.
pub fn last_observed(values: &[Option<i64>]) -> Option<i64> {
    values.iter().rev().find_map(|value| *value)
}

/// How a rate series' sum moved over each entry of [`PERIODS`] against the
/// same number of days just before it, as a whole percentage.
///
/// Complete UTC days only. The last slot is today, which GitHub is still
/// filling, so it is dropped before either window is cut; a half-counted day
/// compared with a whole one reads as a fall that never happened. `Some` only
/// when every day of both windows was observed and the earlier sum is above
/// zero: a gap is unknown traffic, and summing round it would also read as a
/// fall, while a zero base has no percentage at all. Averaging per observed
/// day was rejected here: both windows are meant to be equal spans, and a
/// per-day rate compares two different sets of days while hiding that either
/// window was incomplete. An event's impact line
/// ([`crate::routes::html::repo::event_impact`]) does average per observed day,
/// because its after-window is still filling and is shorter than its
/// before-window by design, so equal spans are not on offer there. "All" has
/// no earlier window and is always `None`, as
/// [`crate::routes::html::delta_badge`] leaves it blank.
pub fn per_period_vs_previous(values: &[Option<i64>]) -> [Option<i64>; PERIOD_COUNT] {
    let complete = &values[..values.len().saturating_sub(1)];
    PERIODS.map(|(days, _)| {
        let n = usize::try_from(days).ok().filter(|n| *n > 0)?;
        let split = complete.len().checked_sub(n)?;
        let start = split.checked_sub(n)?;
        // `Option`'s `Sum` is `None` as soon as one day is.
        let current: i64 = complete[split..].iter().copied().sum::<Option<i64>>()?;
        let previous: i64 = complete[start..split]
            .iter()
            .copied()
            .sum::<Option<i64>>()?;
        if previous <= 0 {
            return None;
        }
        Some(((current - previous) as f64 * 100.0 / previous as f64).round() as i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_into_treats_a_gap_as_unknown_not_zero() {
        let mut total = vec![None, Some(1), None];
        add_into(&mut total, [Some(5), None, None].into_iter());
        assert_eq!(total, vec![Some(5), Some(1), None]);
    }

    #[test]
    fn add_into_stops_at_the_shorter_of_the_two() {
        let mut total = vec![None, None];
        add_into(&mut total, [Some(1), Some(2), Some(3)].into_iter());
        assert_eq!(total, vec![Some(1), Some(2)]);
    }

    #[test]
    fn growth_counts_the_movement_of_the_windows_first_day() {
        // +100 on the first of the window's three days: the level before the
        // window is known, so that day's movement is growth.
        let values = [Some(100), Some(200), Some(200), Some(200)];
        assert_eq!(growth(&values, 1), Some(100));
        // The day before the window is not part of it.
        assert_eq!(growth(&values, 2), Some(0));
    }

    #[test]
    fn growth_with_no_reading_before_the_window_anchors_on_the_first_one_inside() {
        // One reading in the window: nothing is known to have moved, and the
        // repo's whole star count is not growth.
        assert_eq!(growth(&[None, None, Some(400)], 1), Some(0));
        assert_eq!(growth(&[None, None, Some(100), Some(140)], 1), Some(40));
        // "All" has nothing before it by definition.
        assert_eq!(growth(&[Some(100), Some(100), Some(140)], 0), Some(40));
    }

    #[test]
    fn growth_is_none_when_nothing_in_the_window_was_observed() {
        // An empty cell, not a confident zero.
        assert_eq!(growth(&[None, None], 1), None);
        assert_eq!(growth(&[None, None], 0), None);
        assert_eq!(growth(&[], 0), None);
    }

    #[test]
    fn growth_reports_a_fall() {
        assert_eq!(growth(&[Some(140), Some(137)], 1), Some(-3));
        assert_eq!(growth(&[Some(140), Some(137)], 0), Some(-3));
    }

    #[test]
    fn a_seven_day_growth_holds_seven_days_of_movement() {
        // One star a day for forty days.
        let values: Vec<Option<i64>> = (1..=40).map(Some).collect();
        let figures = growth_per_period(&values);
        assert_eq!(figures[0], Some(7));
        assert_eq!(figures[1], Some(30));
        // Ninety days is longer than the history: everything since the first
        // reading, as at "All".
        assert_eq!(figures[2], Some(39));
        assert_eq!(figures[PERIOD_COUNT - 1], Some(39));
    }

    #[test]
    fn downloads_removed_reconciles_the_line_with_the_badge() {
        // Forty days. A release holding 1,600 leaves eight days ago while the
        // rest gain 12: 1,612 before, 24 after.
        let mut levels = vec![Some(1000); 40];
        let mut gained = vec![Some(0); 40];
        levels[20..31].fill(Some(1612));
        gained[20] = Some(612);
        levels[31..].fill(Some(24));
        gained[31] = Some(12);
        // Unread days carry the level and gain nothing known.
        gained[35] = None;

        let removed = downloads_removed(&levels, &gained);
        // Nine days back is outside the last seven.
        assert_eq!(removed[0], None);
        assert_eq!(removed[1], Some(1600));
        assert_eq!(removed[PERIOD_COUNT - 1], Some(1600));
        // Opening level + growth - removed = closing level.
        assert_eq!(1000 + sum_observed(&gained).unwrap() - 1600, 24);
    }

    #[test]
    fn a_removal_on_the_first_day_of_the_window_is_inside_it() {
        let mut levels = vec![Some(500); 30];
        levels[23..].fill(Some(0));
        let gained = vec![Some(0); 30];
        assert_eq!(downloads_removed(&levels, &gained)[0], Some(500));
    }

    #[test]
    fn a_total_that_never_fell_has_nothing_removed_from_it() {
        // An old asset first read halfway raises the total without a gain.
        let levels = [None, Some(10), Some(10), Some(410), Some(415)];
        let gained = [None, Some(0), None, Some(0), Some(5)];
        assert_eq!(downloads_removed(&levels, &gained), [None; PERIOD_COUNT]);
        // Five left while twenty arrived: no fall to explain.
        assert_eq!(
            downloads_removed(&[Some(10), Some(25)], &[Some(0), Some(20)]),
            [None; PERIOD_COUNT]
        );
        assert_eq!(downloads_removed(&[], &[]), [None; PERIOD_COUNT]);
    }

    #[test]
    fn sum_observed_is_none_only_when_nothing_was_observed() {
        assert_eq!(sum_observed(&[None, None]), None);
        // An observed zero is a number, not a gap.
        assert_eq!(sum_observed(&[None, Some(0)]), Some(0));
        assert_eq!(sum_observed(&[Some(3), None, Some(4)]), Some(7));
    }

    #[test]
    fn per_period_slices_the_same_tails_the_client_zooms_to() {
        let values: Vec<Option<i64>> = (0..400).map(|i| Some(i as i64)).collect();
        let figures = per_period(&values, |slice| Some(slice.len() as i64));
        for (i, (days, _)) in PERIODS.iter().enumerate() {
            let expected = if *days > 0 { (*days).min(400) } else { 400 };
            assert_eq!(figures[i], Some(expected), "period {days}");
        }
    }

    #[test]
    fn last_observed_skips_trailing_gaps() {
        assert_eq!(last_observed(&[Some(3), Some(5), None]), Some(5));
        assert_eq!(last_observed(&[None, None]), None);
        assert_eq!(last_observed(&[]), None);
    }

    #[test]
    fn per_period_does_not_overrun_a_short_series() {
        let values = vec![Some(1), Some(2)];
        let figures = per_period(&values, |slice| Some(slice.len() as i64));
        // The 7-day column over two days of history is two days, not a panic.
        assert_eq!(figures[0], Some(2));
    }

    /// Fourteen complete days and today's partial bucket.
    fn fortnight(previous: [Option<i64>; 7], current: [Option<i64>; 7]) -> Vec<Option<i64>> {
        let mut values = previous.to_vec();
        values.extend(current);
        values.push(Some(999));
        values
    }

    #[test]
    fn views_change_compares_complete_windows_and_drops_today() {
        // Previous week 70, current week 140; today's 999 is not counted.
        let out = per_period_vs_previous(&fortnight([Some(10); 7], [Some(20); 7]));
        assert_eq!(out[0], Some(100));
        // Thirty days need sixty complete days; fourteen are not enough.
        assert_eq!(out[1], None);
    }

    #[test]
    fn views_change_reports_a_fall_rounded_to_a_whole_percent() {
        // anki_miner_android, Sep 17-23 against Sep 24-30: 26 then 15.
        let previous = [4, 4, 4, 2, 1, 2, 9].map(Some);
        let current = [0, 2, 0, 2, 2, 2, 7].map(Some);
        assert_eq!(
            per_period_vs_previous(&fortnight(previous, current))[0],
            Some(-42)
        );
    }

    #[test]
    fn a_gap_in_either_window_gives_no_change() {
        // A missing day is unknown traffic, not a fall.
        let mut previous = [Some(10); 7];
        previous[3] = None;
        assert_eq!(
            per_period_vs_previous(&fortnight(previous, [Some(20); 7]))[0],
            None
        );
        let mut current = [Some(20); 7];
        current[6] = None;
        assert_eq!(
            per_period_vs_previous(&fortnight([Some(10); 7], current))[0],
            None
        );
        // Today's bucket may be a gap without hiding anything.
        let mut values = fortnight([Some(10); 7], [Some(20); 7]);
        *values.last_mut().unwrap() = None;
        assert_eq!(per_period_vs_previous(&values)[0], Some(100));
    }

    #[test]
    fn a_zero_base_gives_no_change() {
        // Nothing to divide by: no percentage, not "+Infinity%".
        let out = per_period_vs_previous(&fortnight([Some(0); 7], [Some(5); 7]));
        assert_eq!(out[0], None);
    }

    #[test]
    fn all_never_has_a_previous_window() {
        let values: Vec<Option<i64>> = vec![Some(1); 800];
        let out = per_period_vs_previous(&values);
        let all = PERIODS.iter().position(|(days, _)| *days < 0).unwrap();
        assert_eq!(out[all], None);
        // A year does: 730 complete days are there.
        let year = PERIODS.iter().position(|(days, _)| *days == 365).unwrap();
        assert_eq!(out[year], Some(0));
    }
}
