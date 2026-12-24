//! Dense per-day readers for stats and container pulls, and the spans that size
//! their windows. Release downloads have their own arithmetic in `downloads`.

use rusqlite::{Connection, OptionalExtension, params};

// For the doc links only.
#[cfg(doc)]
use super::latest_downloads_total;
use crate::errors::DbError;
use crate::types::Metric;

/// One slot per UTC day across the trailing `days` window ending today,
/// whether or not that day was observed. The single source of truth for chart
/// series shape — every page that plots `repo_stats` goes through here, so a
/// gap means the same thing everywhere.
///
/// Returning observed rows only would be the wrong shape for a chart: a
/// collector that ran on Monday and Thursday would draw those two points as
/// adjacent, silently compressing the week.
///
/// How an unobserved day is filled depends on the metric
/// ([`Metric::carries_forward`]):
///
/// * **Snapshot metrics** (stars, forks, watchers, issues, PRs) carry forward
///   the last value observed at or before that day. "No observation" is not
///   "value changed", so a gap between two syncs is a flat line, not a hole
///   and never a drop to zero. The carry is *seeded* from the latest observed
///   row strictly before the window, so a window that opens mid-history starts
///   at the right level rather than with a run of nulls. `None` therefore
///   appears only for days preceding the first observation ever.
/// * **Rate metrics** (the four traffic columns) stay `None`. A day with no
///   traffic row is unknown activity; repeating the previous day's count would
///   fabricate visits.
///
/// `days == 0` is an empty range, not "all time": there is no unbounded dense
/// window.
pub fn dense_series(
    conn: &Connection,
    repo_id: i64,
    metric: Metric,
    days: u32,
) -> Result<Vec<(String, Option<i64>)>, DbError> {
    if days == 0 {
        return Ok(Vec::new());
    }
    let col = metric.column();
    let today = chrono::Utc::now().date_naive();
    let start = today - chrono::Duration::days(i64::from(days) - 1);
    let (start_str, end_str) = (start.to_string(), today.to_string());

    // Observed rows inside the window, keyed by date for O(1) lookup while
    // walking the calendar below. No ORDER BY: the calendar walk supplies the
    // ordering, this is only a lookup table.
    //
    // Never SUM(uniques) across days: GitHub's weekly uniques deduplicates
    // visitors across days, so a sum is arithmetically wrong. This reads the
    // raw daily column with no aggregation, and must stay that way.
    let mut stmt = conn.prepare(&format!(
        "SELECT date, {col} FROM repo_stats
         WHERE repo_id = ?1 AND {col} IS NOT NULL AND date >= ?2 AND date <= ?3"
    ))?;
    let observed: std::collections::HashMap<String, i64> = stmt
        .query_map(params![repo_id, start_str, end_str], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<Result<_, _>>()?;

    // The pre-window seed. Only snapshot metrics need it — for a rate metric
    // an earlier day says nothing about a later one.
    let mut carried = if metric.carries_forward() {
        conn.query_row(
            &format!(
                "SELECT {col} FROM repo_stats
                 WHERE repo_id = ?1 AND {col} IS NOT NULL AND date < ?2
                 ORDER BY date DESC LIMIT 1"
            ),
            params![repo_id, start_str],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    } else {
        None
    };

    let carries = metric.carries_forward();
    let mut out = Vec::with_capacity(days as usize);
    for offset in 0..i64::from(days) {
        let date = (start + chrono::Duration::days(offset)).to_string();
        let observed_today = observed.get(&date).copied();
        if observed_today.is_some() {
            carried = observed_today;
        }
        out.push((date, if carries { carried } else { observed_today }));
    }
    Ok(out)
}

/// Per-day cumulative GHCR pull count, dense over the trailing `days` window
/// ending today — the `pulls_total` chart series.
///
/// One value per repo per day, so this is the snapshot carry-forward of
/// [`dense_series`] against a different table: seed from the newest row
/// strictly before the window, fill unobserved days with the last observed
/// value, `None` only before the first observation ever.
///
/// `days == 0` is an empty range, matching [`dense_series`].
pub fn dense_container_pulls(
    conn: &Connection,
    repo_id: i64,
    days: u32,
) -> Result<Vec<(String, Option<i64>)>, DbError> {
    if days == 0 {
        return Ok(Vec::new());
    }
    let today = chrono::Utc::now().date_naive();
    let start = today - chrono::Duration::days(i64::from(days) - 1);
    let (start_str, end_str) = (start.to_string(), today.to_string());

    // Observed rows inside the window, keyed by date for O(1) lookup while
    // walking the calendar below.
    let mut stmt = conn.prepare(
        "SELECT date, pull_count FROM container_pulls
         WHERE repo_id = ?1 AND date >= ?2 AND date <= ?3",
    )?;
    let observed: std::collections::HashMap<String, i64> = stmt
        .query_map(params![repo_id, start_str, end_str], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<Result<_, _>>()?;

    // The pre-window seed: the newest reading before the window opens.
    let mut carried = conn
        .query_row(
            "SELECT pull_count FROM container_pulls
             WHERE repo_id = ?1 AND date < ?2
             ORDER BY date DESC LIMIT 1",
            params![repo_id, start_str],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;

    let mut out = Vec::with_capacity(days as usize);
    for offset in 0..i64::from(days) {
        let date = (start + chrono::Duration::days(offset)).to_string();
        if let Some(count) = observed.get(&date) {
            carried = Some(*count);
        }
        out.push((date, carried));
    }
    Ok(out)
}

/// The earliest day watchpost has any chartable observation for, or `None` for
/// a repo that has never been synced. Backs the "All" period, which spans from
/// here to today.
pub fn first_observed_date(conn: &Connection, repo_id: i64) -> Result<Option<String>, DbError> {
    let date = conn.query_row(
        "SELECT MIN(d) FROM (
             SELECT MIN(date) AS d FROM repo_stats WHERE repo_id = ?1
             UNION ALL
             SELECT MIN(date) FROM release_assets WHERE repo_id = ?1
             UNION ALL
             SELECT MIN(date) FROM container_pulls WHERE repo_id = ?1
         )",
        params![repo_id],
        |r| r.get::<_, Option<String>>(0),
    )?;
    Ok(date)
}

/// How many days of history a repo has, counting both ends — a repo first
/// observed today spans one day, and one never synced spans none.
///
/// The measure both full-history readers share: the repo page floors it so a
/// one-column chart does not look broken, the export does not because a data
/// file has no such problem. Keeping the span itself in one place is what
/// stops the two drifting apart.
///
/// A stored date in the future (clock skew) would give a negative span; the
/// `unwrap_or(0)` catches that along with the never-synced case.
pub fn history_span(conn: &Connection, repo_id: i64) -> Result<u32, DbError> {
    let today = chrono::Utc::now().date_naive();
    let span = first_observed_date(conn, repo_id)?
        .and_then(|date| chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok())
        .map_or(0, |first| (today - first).num_days() + 1);
    Ok(u32::try_from(span).unwrap_or(0))
}

/// How many days of star history the tracked portfolio spans, counting both
/// ends — the analytics chart's "All".
///
/// Deliberately not `SELECT MIN(date) FROM repo_stats`: migration v2 dropped
/// `idx_repo_stats_date` because nothing reads that table `date`-first, and a
/// bare `MIN(date)` would scan every row in it to find one value. The correlated
/// subquery keeps one index seek per repo, which the `(repo_id, date)` primary
/// key serves, driven by the handful of rows `idx_repos_tracked` supplies.
///
/// Stars only, and only tracked visible repos: the chart plots the portfolio's
/// star total, so its "All" is the first day one of *those* repos had a star
/// count. A repo the page does not chart must not stretch its axis.
///
/// Zero when nothing has been observed, and zero rather than a negative span if
/// a stored date is somehow in the future — the same contract [`history_span`]
/// keeps.
pub fn portfolio_history_span(conn: &Connection) -> Result<u32, DbError> {
    let first: Option<String> = conn.query_row(
        "SELECT MIN(first) FROM (
             SELECT (SELECT MIN(date) FROM repo_stats s
                      WHERE s.repo_id = r.id AND s.stars IS NOT NULL) AS first
               FROM repos r
              WHERE r.tracked = 1 AND r.hidden = 0
         )",
        [],
        |r| r.get(0),
    )?;
    let today = chrono::Utc::now().date_naive();
    let span = first
        .and_then(|date| chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok())
        .map_or(0, |first| (today - first).num_days() + 1);
    Ok(u32::try_from(span).unwrap_or(0))
}

/// GHCR container pulls to date: the newest observed `pull_count`.
///
/// One row already carries the whole cumulative counter, so there is nothing to
/// sum across — unlike [`latest_downloads_total`], where the figure is spread
/// over one row per release asset and only the newest row of each pair counts.
/// Summing here would add every day's snapshot of the same counter and report a
/// number several times the truth.
///
/// This is the value [`dense_container_pulls`] carries into its last day, which
/// is what makes this figure and the last point of that chart the same number by
/// construction rather than by agreement.
///
/// `None` for a repo whose registry page has never been read — including every
/// repo that publishes no image at all, since [`crate::ghcr::GhcrClient`] treats
/// a 404 as "nothing to record" rather than a zero.
pub fn latest_container_pulls(conn: &Connection, repo_id: i64) -> Result<Option<i64>, DbError> {
    Ok(conn
        .query_row(
            "SELECT pull_count FROM container_pulls
             WHERE repo_id = ?1
             ORDER BY date DESC LIMIT 1",
            params![repo_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{
        days_ago, seed_asset, seed_repo, seed_tracked_repo, snap, test_conn, traffic_days, values,
    };
    use crate::db::queries::{
        mark_hidden, upsert_container_pulls, upsert_stats, upsert_traffic_days,
    };
    use crate::types::{StatSnapshot, TrafficKind};

    #[test]
    fn dense_series_spans_the_whole_window_ending_today() {
        let c = test_conn();
        seed_repo(&c, 1);
        let rows = dense_series(&c, 1, Metric::Stars, 7).unwrap();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[0].0, days_ago(6));
        assert_eq!(rows[6].0, days_ago(0));
        // Strictly increasing, one slot per calendar day, no duplicates.
        let dates: Vec<&str> = rows.iter().map(|(d, _)| d.as_str()).collect();
        let mut sorted = dates.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(dates, sorted);
    }

    #[test]
    fn dense_series_carries_snapshot_metric_over_gaps() {
        // Observed on two days only; the unobserved days between them are the
        // last known value, never a hole and never zero.
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(6), &snap!(stars: Some(10))).unwrap();
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(14))).unwrap();
        let rows = dense_series(&c, 1, Metric::Stars, 7).unwrap();
        assert_eq!(
            values(&rows),
            vec![
                Some(10),
                Some(10),
                Some(10),
                Some(10),
                Some(14),
                Some(14),
                Some(14)
            ]
        );
        assert!(!values(&rows).iter().any(|v| v.is_none()));
    }

    #[test]
    fn dense_series_keeps_rate_metric_gaps_as_none() {
        // A day with no traffic row means "not observed", not "zero views" —
        // the four traffic metrics must render as gaps, never carry forward.
        let c = test_conn();
        seed_repo(&c, 1);
        let (d4, d1) = (days_ago(4), days_ago(1));
        upsert_traffic_days(
            &c,
            1,
            TrafficKind::Views,
            &traffic_days(&[(&d4, 5, 3), (&d1, 8, 4)]),
        )
        .unwrap();
        let rows = dense_series(&c, 1, Metric::ViewsCount, 5).unwrap();
        assert_eq!(values(&rows), vec![Some(5), None, None, Some(8), None]);
    }

    #[test]
    fn dense_series_seeds_from_the_latest_row_before_the_window() {
        // The only observation predates the window entirely: every slot still
        // carries it, so a mid-window start is not rendered as "no data".
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(40), &snap!(stars: Some(7))).unwrap();
        upsert_stats(&c, 1, &days_ago(60), &snap!(stars: Some(3))).unwrap();
        let rows = dense_series(&c, 1, Metric::Stars, 5).unwrap();
        // Seeded from the *latest* pre-window row (7), not the earliest (3).
        assert_eq!(values(&rows), vec![Some(7); 5]);
    }

    #[test]
    fn dense_series_seed_is_superseded_by_an_in_window_row() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(40), &snap!(stars: Some(7))).unwrap();
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(9))).unwrap();
        let rows = dense_series(&c, 1, Metric::Stars, 5).unwrap();
        assert_eq!(
            values(&rows),
            vec![Some(7), Some(7), Some(9), Some(9), Some(9)]
        );
    }

    #[test]
    fn dense_series_is_none_before_the_first_observation_ever() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(9))).unwrap();
        let rows = dense_series(&c, 1, Metric::Stars, 5).unwrap();
        assert_eq!(values(&rows), vec![None, None, Some(9), Some(9), Some(9)]);
    }

    #[test]
    fn dense_series_with_no_rows_is_all_none_at_full_length() {
        let c = test_conn();
        seed_repo(&c, 1);
        let rows = dense_series(&c, 1, Metric::Stars, 30).unwrap();
        assert_eq!(rows.len(), 30);
        assert!(rows.iter().all(|(_, v)| v.is_none()));
    }

    #[test]
    fn dense_series_ignores_other_repos_rows() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_repo(&c, 2);
        upsert_stats(&c, 2, &days_ago(3), &snap!(stars: Some(99))).unwrap();
        let rows = dense_series(&c, 1, Metric::Stars, 5).unwrap();
        assert!(rows.iter().all(|(_, v)| v.is_none()), "{rows:?}");
    }

    #[test]
    fn first_observed_date_spans_stats_and_assets() {
        let c = test_conn();
        seed_repo(&c, 1);
        assert_eq!(first_observed_date(&c, 1).unwrap(), None);
        upsert_stats(&c, 1, "2026-08-05", &snap!(stars: Some(1))).unwrap();
        assert_eq!(
            first_observed_date(&c, 1).unwrap(),
            Some("2026-08-05".into())
        );
        // An older release row moves the start back: "all" must reach the
        // earliest observation of any kind, not just of stats.
        seed_asset(&c, 1, "2026-07-01", "a.bin", 3);
        assert_eq!(
            first_observed_date(&c, 1).unwrap(),
            Some("2026-07-01".into())
        );
        // Container pulls count too: a docker-only repo has nothing else.
        upsert_container_pulls(&c, 1, "2026-06-15", 8).unwrap();
        assert_eq!(
            first_observed_date(&c, 1).unwrap(),
            Some("2026-06-15".into())
        );
    }

    #[test]
    fn dense_container_pulls_carries_forward() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_container_pulls(&c, 1, &days_ago(5), 40).unwrap();
        upsert_container_pulls(&c, 1, &days_ago(2), 70).unwrap();
        let rows = dense_container_pulls(&c, 1, 10).unwrap();
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0].1, None, "before the first observation stays None");
        assert_eq!(rows[4].1, Some(40), "observation day");
        assert_eq!(rows[6].1, Some(40), "a gap carries the last value");
        assert_eq!(rows[9].1, Some(70), "today carries the newest value");
    }

    #[test]
    fn dense_container_pulls_seeds_from_before_the_window() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_container_pulls(&c, 1, &days_ago(30), 15).unwrap();
        let rows = dense_container_pulls(&c, 1, 7).unwrap();
        assert!(rows.iter().all(|(_, v)| *v == Some(15)), "{rows:?}");
        assert!(dense_container_pulls(&c, 1, 0).unwrap().is_empty());
    }

    #[test]
    fn dense_container_pulls_ignores_other_repos() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_repo(&c, 2);
        upsert_container_pulls(&c, 2, &days_ago(1), 99).unwrap();
        let rows = dense_container_pulls(&c, 1, 3).unwrap();
        assert!(rows.iter().all(|(_, v)| v.is_none()), "{rows:?}");
    }

    #[test]
    fn latest_container_pulls_is_the_newest_reading_not_a_sum() {
        let c = test_conn();
        seed_repo(&c, 1);
        assert_eq!(latest_container_pulls(&c, 1).unwrap(), None);
        upsert_container_pulls(&c, 1, &days_ago(5), 40).unwrap();
        upsert_container_pulls(&c, 1, &days_ago(2), 70).unwrap();
        // 70, not the 110 a bare SUM over two cumulative snapshots gives.
        assert_eq!(latest_container_pulls(&c, 1).unwrap(), Some(70));
    }

    #[test]
    fn latest_container_pulls_ignores_other_repos() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_repo(&c, 2);
        upsert_container_pulls(&c, 2, &days_ago(1), 99).unwrap();
        assert_eq!(latest_container_pulls(&c, 1).unwrap(), None);
    }

    #[test]
    fn dense_series_of_zero_days_is_empty() {
        // No "all time" dense window exists — unlike `series`, 0 is not a
        // sentinel here, it is simply an empty range.
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(1), &snap!(stars: Some(5))).unwrap();
        assert!(dense_series(&c, 1, Metric::Stars, 0).unwrap().is_empty());
    }

    #[test]
    fn portfolio_span_covers_the_earliest_tracked_star_row() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        seed_tracked_repo(&c, 2);
        upsert_stats(&c, 1, &days_ago(99), &snap!(stars: Some(10))).unwrap();
        upsert_stats(&c, 2, &days_ago(9), &snap!(stars: Some(3))).unwrap();

        // Both ends counted: 99 days back plus today is 100 slots.
        assert_eq!(portfolio_history_span(&c).unwrap(), 100);
    }

    #[test]
    fn portfolio_span_ignores_untracked_and_hidden_repos() {
        let c = test_conn();
        // Untracked: seeded but never `set_tracked`.
        seed_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(399), &snap!(stars: Some(900))).unwrap();
        // Tracked upstream once, hidden since.
        seed_tracked_repo(&c, 2);
        mark_hidden(&c, &[2]).unwrap();
        upsert_stats(&c, 2, &days_ago(299), &snap!(stars: Some(500))).unwrap();
        seed_tracked_repo(&c, 3);
        upsert_stats(&c, 3, &days_ago(9), &snap!(stars: Some(3))).unwrap();

        // A repo the page does not chart must not stretch its axis.
        assert_eq!(portfolio_history_span(&c).unwrap(), 10);
    }

    #[test]
    fn portfolio_span_is_zero_with_nothing_observed() {
        let c = test_conn();
        assert_eq!(portfolio_history_span(&c).unwrap(), 0);

        seed_tracked_repo(&c, 1);
        assert_eq!(portfolio_history_span(&c).unwrap(), 0);

        // A row exists but its star count does not: not observed is not zero.
        upsert_stats(&c, 1, &days_ago(5), &snap!(forks: Some(2))).unwrap();
        assert_eq!(portfolio_history_span(&c).unwrap(), 0);
    }
}
