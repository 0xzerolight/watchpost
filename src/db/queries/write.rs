//! What a sync stores: the day-keyed, NULL-safe upserts and the delta columns
//! computed from them.

use rusqlite::{Connection, params};

// For the doc links only.
#[cfg(doc)]
use super::latest_downloads_total;
use crate::errors::DbError;
use crate::types::{AssetSnapshot, PopularDay, StatSnapshot, TrafficDay, TrafficKind};

/// Builds the NULL-safe last-write-wins `SET` fragment for one nullable
/// column (substrate rule 1). NULL incoming means "not observed this run",
/// never "observed as zero", so it keeps the existing value; any non-NULL
/// value replaces what is stored.
///
/// This is the rule for writers that send a **full snapshot** of a counter
/// GitHub can report lower than before — [`upsert_stats`]. Stars, forks,
/// watchers, issues and PRs all fall in normal use (unstars, closed issues,
/// merged PRs), and a MAX rule would pin the day's row to its intraday peak
/// and silently drop every decrease. Compare [`null_safe_max_clause`].
fn null_safe_last_clause(col: &str) -> String {
    format!("{col} = COALESCE(excluded.{col}, t.{col})")
}

/// Builds the NULL-safe monotonic MAX `SET` fragment for one nullable
/// counter column (substrate rule 1). Scalar `MAX()` returns NULL if *any*
/// argument is NULL, which would clobber a previously observed value when a
/// partial sync brings in NULL for this column, hence the CASE guard.
///
/// This is the rule for writers whose value may be a **partial view of the
/// same quantity** another writer reports in full, so the larger observation
/// is the more complete one:
///
/// - [`insert_star_history`] replays stargazer pages into a running total,
///   truncated wherever the per-cycle page budget ran out. Last-write-wins
///   here would overwrite the true count from [`upsert_stats`] with a
///   fraction of it.
/// - [`upsert_traffic_days`] rewrites GitHub's rolling 14-day window every
///   cycle, and the current day is still accumulating when it is read.
fn null_safe_max_clause(col: &str) -> String {
    format!(
        "{col} = CASE WHEN excluded.{col} IS NULL THEN t.{col} \
         ELSE MAX(COALESCE(t.{col}, 0), excluded.{col}) END"
    )
}

/// Record one day's counter snapshot. Each column keeps the **last**
/// observation of the day rather than the day's maximum — see
/// [`null_safe_last_clause`] for why these counters must be allowed to fall.
pub fn upsert_stats(
    conn: &Connection,
    repo_id: i64,
    date: &str,
    s: &StatSnapshot,
) -> Result<(), DbError> {
    let cols = ["stars", "forks", "watchers", "issues", "prs"];
    let set_clause = cols
        .iter()
        .map(|c| null_safe_last_clause(c))
        .collect::<Vec<_>>()
        .join(",\n  ");
    let sql = format!(
        "INSERT INTO repo_stats AS t (repo_id, date, stars, forks, watchers, issues, prs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(repo_id, date) DO UPDATE SET\n  {set_clause}"
    );
    conn.execute(
        &sql,
        params![repo_id, date, s.stars, s.forks, s.watchers, s.issues, s.prs],
    )?;
    Ok(())
}

pub fn upsert_traffic_days(
    conn: &Connection,
    repo_id: i64,
    kind: TrafficKind,
    days: &[TrafficDay],
) -> Result<(), DbError> {
    let (count_col, uniques_col) = match kind {
        TrafficKind::Views => ("views_count", "views_uniques"),
        TrafficKind::Clones => ("clones_count", "clones_uniques"),
    };
    let sql = format!(
        "INSERT INTO repo_stats AS t (repo_id, date, {count_col}, {uniques_col})
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(repo_id, date) DO UPDATE SET
  {},
  {}",
        null_safe_max_clause(count_col),
        null_safe_max_clause(uniques_col)
    );
    let mut stmt = conn.prepare(&sql)?;
    for day in days {
        // Traffic timestamps truncated at this layer: GitHub sends
        // `2026-08-01T00:00:00Z`, schema dates are plain `YYYY-MM-DD`.
        let date = day.timestamp.split('T').next().unwrap_or(&day.timestamp);
        stmt.execute(params![repo_id, date, day.count, day.uniques])?;
    }
    Ok(())
}

pub fn upsert_referrers(
    conn: &Connection,
    repo_id: i64,
    date: &str,
    rows: &[PopularDay],
) -> Result<(), DbError> {
    let mut stmt = conn.prepare(
        "INSERT INTO repo_referrers AS t (repo_id, date, referrer, count, uniques)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(repo_id, date, referrer) DO UPDATE SET
           count = MAX(t.count, excluded.count),
           uniques = MAX(t.uniques, excluded.uniques)",
    )?;
    for row in rows {
        stmt.execute(params![repo_id, date, row.name, row.count, row.uniques])?;
    }
    Ok(())
}

pub fn upsert_paths(
    conn: &Connection,
    repo_id: i64,
    date: &str,
    rows: &[PopularDay],
) -> Result<(), DbError> {
    let mut stmt = conn.prepare(
        "INSERT INTO repo_popular_paths AS t (repo_id, date, path, title, count, uniques)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(repo_id, date, path) DO UPDATE SET
           title = COALESCE(excluded.title, t.title),
           count = MAX(t.count, excluded.count),
           uniques = MAX(t.uniques, excluded.uniques)",
    )?;
    for row in rows {
        stmt.execute(params![
            repo_id,
            date,
            row.name,
            row.title,
            row.count,
            row.uniques
        ])?;
    }
    Ok(())
}

/// Delete `date`'s rows for assets missing from `keep`, the complete asset list
/// of a `/releases` read made that day.
///
/// A day's rows have to be that day's last reading, not the union of every
/// poll: the download total sums the newest day (see [`latest_downloads_total`]),
/// so an asset renamed between two polls would otherwise sit on the day under
/// both names and count twice until the next day's read. Kept apart from
/// [`upsert_release_assets`] rather than folded into it, because that upsert
/// merges one row at a time and is also how tests seed a day asset by asset; a
/// prune inside it would delete the rows written just before.
pub fn prune_release_assets(
    conn: &Connection,
    repo_id: i64,
    date: &str,
    keep: &[AssetSnapshot],
) -> Result<(), DbError> {
    let keep: std::collections::HashSet<(&str, &str)> = keep
        .iter()
        .map(|a| (a.release_tag.as_str(), a.asset_name.as_str()))
        .collect();
    let stored: Vec<(String, String)> = conn
        .prepare(
            "SELECT release_tag, asset_name FROM release_assets
             WHERE repo_id = ?1 AND date = ?2",
        )?
        .query_map(params![repo_id, date], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut delete = conn.prepare(
        "DELETE FROM release_assets
         WHERE repo_id = ?1 AND date = ?2 AND release_tag = ?3 AND asset_name = ?4",
    )?;
    for (tag, name) in &stored {
        if !keep.contains(&(tag.as_str(), name.as_str())) {
            delete.execute(params![repo_id, date, tag, name])?;
        }
    }
    Ok(())
}

/// Record one read of a repo's release list on `date`: the day itself in
/// `release_readings`, and a row for each asset in `rows`.
///
/// `rows` may be empty, and the day is recorded all the same. An empty list is
/// an observed zero, and without the day it looked like a day nobody read (see
/// `migrate_v6`). Written here rather than by a call of its own, so no asset
/// row can exist on a day the readers below do not know was read.
///
/// A second reading the same day keeps the higher count, so a poll racing an
/// earlier one never moves a counter backwards, unless the two carry different
/// upload times. Then they are two assets under one name, the old one deleted
/// and the new one uploaded in its place, and the newer reading replaces the
/// row whole: a MAX would pin the deleted asset's count to the new asset's
/// upload time, and the download growth figures would count it as new. An
/// unknown upload time never erases a known one.
///
/// Each asset's upload time is also stamped onto its earlier rows that lack
/// one: the rows written before watchpost recorded it. That is what lets the
/// growth figures recognise a release first read before the upgrade as new.
/// The stamp rides `idx_assets_series` and finds nothing to do after an
/// asset's first sync.
pub fn upsert_release_assets(
    conn: &Connection,
    repo_id: i64,
    date: &str,
    rows: &[AssetSnapshot],
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO release_readings (repo_id, date) VALUES (?1, ?2)
         ON CONFLICT(repo_id, date) DO NOTHING",
        params![repo_id, date],
    )?;
    let mut stmt = conn.prepare(
        "INSERT INTO release_assets AS t
             (repo_id, date, release_tag, asset_name, download_count, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(repo_id, date, release_tag, asset_name) DO UPDATE SET
           -- download_count is NOT NULL; scalar MAX is safe here, unlike the
           -- nullable columns rule 1 guards against. A NULL upload time on
           -- either side makes the `<>` NULL, which keeps the MAX.
           download_count = CASE WHEN excluded.created_at <> t.created_at
                                 THEN excluded.download_count
                                 ELSE MAX(t.download_count, excluded.download_count) END,
           created_at = COALESCE(excluded.created_at, t.created_at)",
    )?;
    let mut stamp = conn.prepare(
        "UPDATE release_assets SET created_at = ?4
         WHERE repo_id = ?1 AND release_tag = ?2 AND asset_name = ?3 AND created_at IS NULL",
    )?;
    for row in rows {
        stmt.execute(params![
            repo_id,
            date,
            row.release_tag,
            row.asset_name,
            row.download_count,
            row.created_at
        ])?;
        if let Some(created_at) = &row.created_at {
            stamp.execute(params![
                repo_id,
                row.release_tag,
                row.asset_name,
                created_at
            ])?;
        }
    }
    Ok(())
}

/// Record the day's cumulative GHCR pull count for a repo. Monotonic MAX on
/// conflict, like [`upsert_release_assets`]: a scrape racing an earlier one
/// on the same day must never move the counter backwards.
pub fn upsert_container_pulls(
    conn: &Connection,
    repo_id: i64,
    date: &str,
    pull_count: i64,
) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO container_pulls AS t (repo_id, date, pull_count)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(repo_id, date) DO UPDATE SET
           -- pull_count is NOT NULL; scalar MAX is safe here.
           pull_count = MAX(t.pull_count, excluded.pull_count)",
        params![repo_id, date, pull_count],
    )?;
    Ok(())
}

/// Backfill `stars` from replayed stargazer pages. Deliberately keeps the
/// monotonic MAX rule that [`upsert_stats`] no longer uses: these totals are
/// truncated wherever the page budget ran out, so the larger of the two
/// observations is the trustworthy one — see [`null_safe_max_clause`].
pub fn insert_star_history(
    conn: &Connection,
    repo_id: i64,
    days: &[(String, i64)],
) -> Result<(), DbError> {
    let sql = format!(
        "INSERT INTO repo_stats AS t (repo_id, date, stars)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(repo_id, date) DO UPDATE SET
  {}",
        null_safe_max_clause("stars")
    );
    let mut stmt = conn.prepare(&sql)?;
    for (date, stars) in days {
        stmt.execute(params![repo_id, date, stars])?;
    }
    Ok(())
}

/// Recompute `count_delta`/`uniques_delta` for referrers and popular paths
/// over the trailing `window_days`.
pub fn update_deltas_recent(conn: &Connection, window_days: u32) -> Result<(), DbError> {
    update_deltas_table(conn, "repo_referrers", "referrer", window_days)?;
    update_deltas_table(conn, "repo_popular_paths", "path", window_days)?;
    Ok(())
}

/// LAG-based delta computation (ghstats' `UPDATE ... FROM` pattern —
/// substrate rule 3). The outer `UPDATE` rewrites the trailing
/// `window_days`; the LAG CTE spans **twice** that, so the oldest row being
/// updated still sees the predecessor it is a diff against.
///
/// Both bounds are load-bearing. Scoping the CTE to `window_days` too would
/// give the first in-window row `LAG = NULL`, so its delta would become the
/// *full* rolling count — a fake spike at the window edge every cycle. Not
/// scoping it at all sorts every row these tables have ever held for a result
/// the outer `WHERE` then throws away. The bound saves the sort, not the read:
/// SQLite still walks the whole `(repo_id, key, date)` index, which is cheap
/// at the few rows a repo adds per day.
///
/// The predecessor counts only when it is less than 14 days older. `count` is
/// GitHub's rolling 14-day total, so two readings further apart cover disjoint
/// periods and their difference describes nothing that happened: the later
/// count is all new traffic, and the row takes it whole through the
/// `COALESCE`, like a row with no predecessor. A collector outage leaves such
/// a gap; so, routinely, does a long-tail key, because GitHub only returns
/// referrers and paths with traffic in the window. Relying on the CTE's reach
/// for this was the rejected alternative: it is measured from today, so one
/// row's delta changed as the row aged.
pub(super) fn update_deltas_table(
    conn: &Connection,
    table: &str,
    key: &str,
    window_days: u32,
) -> Result<(), DbError> {
    let sql = format!(
        "UPDATE {table} AS t
         SET count_delta = COALESCE(lag_tbl.delta_count, lag_tbl.count),
             uniques_delta = COALESCE(lag_tbl.delta_uniques, lag_tbl.uniques)
         FROM (
             SELECT repo_id, date, {key} AS k, count, uniques,
                    CASE WHEN julianday(date) - julianday(LAG(date) OVER w) < 14
                         THEN count - LAG(count) OVER w END AS delta_count,
                    CASE WHEN julianday(date) - julianday(LAG(date) OVER w) < 14
                         THEN uniques - LAG(uniques) OVER w END AS delta_uniques
             FROM {table}
             WHERE date >= date('now', ?1)
             WINDOW w AS (PARTITION BY repo_id, {key} ORDER BY date)
         ) AS lag_tbl
         WHERE t.repo_id = lag_tbl.repo_id AND t.date = lag_tbl.date AND t.{key} = lag_tbl.k
           AND t.date >= date('now', ?2)"
    );
    let lag_window = format!("-{} day", window_days.saturating_mul(2));
    let window = format!("-{window_days} day");
    conn.execute(&sql, params![lag_window, window])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{
        count_rows, days_ago, seed_referrer, seed_release_asset, seed_repo, snap, test_conn,
        traffic_days,
    };
    use rusqlite::OptionalExtension;

    fn get_stars(conn: &Connection, repo_id: i64, date: &str) -> Option<i64> {
        conn.query_row(
            "SELECT stars FROM repo_stats WHERE repo_id = ?1 AND date = ?2",
            params![repo_id, date],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .flatten()
    }

    fn get_prs(conn: &Connection, repo_id: i64, date: &str) -> Option<i64> {
        conn.query_row(
            "SELECT prs FROM repo_stats WHERE repo_id = ?1 AND date = ?2",
            params![repo_id, date],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .flatten()
    }

    fn get_views(conn: &Connection, repo_id: i64, date: &str) -> (Option<i64>, Option<i64>) {
        conn.query_row(
            "SELECT views_count, views_uniques FROM repo_stats WHERE repo_id = ?1 AND date = ?2",
            params![repo_id, date],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn upsert_stats_records_last_observation() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10))).unwrap();
        // Unstars, closed issues and merged PRs all make these counters fall.
        // A lower snapshot must win, or the row freezes at the intraday peak
        // and the drop is never recorded.
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(7))).unwrap();
        assert_eq!(get_stars(&c, 1, "2026-08-01"), Some(7));
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(12))).unwrap();
        assert_eq!(get_stars(&c, 1, "2026-08-01"), Some(12));
    }

    #[test]
    fn upsert_twice_identical_rowcount() {
        let c = test_conn();
        seed_repo(&c, 1);
        let days = traffic_days(&[("2026-08-01", 5, 3), ("2026-08-02", 8, 4)]);
        upsert_traffic_days(&c, 1, TrafficKind::Views, &days).unwrap();
        upsert_traffic_days(&c, 1, TrafficKind::Views, &days).unwrap();
        assert_eq!(count_rows(&c, "repo_stats"), 2);
        // Rewritten, not added to: the row count alone cannot tell.
        assert_eq!(get_views(&c, 1, "2026-08-01"), (Some(5), Some(3)));
        assert_eq!(get_views(&c, 1, "2026-08-02"), (Some(8), Some(4)));
    }

    #[test]
    fn a_lower_traffic_reading_the_same_day_keeps_the_higher_one() {
        let c = test_conn();
        seed_repo(&c, 1);
        for count in [5, 3] {
            let days = traffic_days(&[("2026-08-01", count, count)]);
            upsert_traffic_days(&c, 1, TrafficKind::Views, &days).unwrap();
        }
        assert_eq!(get_views(&c, 1, "2026-08-01"), (Some(5), Some(5)));
    }

    #[test]
    fn a_day_observed_with_no_traffic_reads_back_as_zero_not_as_unknown() {
        let c = test_conn();
        seed_repo(&c, 1);
        let days = traffic_days(&[("2026-08-01", 0, 0)]);
        upsert_traffic_days(&c, 1, TrafficKind::Views, &days).unwrap();
        assert_eq!(get_views(&c, 1, "2026-08-01"), (Some(0), Some(0)));
    }

    #[test]
    fn missing_day_is_none_not_zero() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10))).unwrap();
        upsert_stats(&c, 1, "2026-08-03", &snap!(stars: Some(11))).unwrap();
        // The unobserved day gets no row at all, never a row reading zero.
        let mut stmt = c
            .prepare(
                "SELECT date FROM repo_stats
                 WHERE repo_id = 1 AND stars IS NOT NULL ORDER BY date",
            )
            .unwrap();
        let dates: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(dates, ["2026-08-01", "2026-08-03"]);
        assert_eq!(get_stars(&c, 1, "2026-08-02"), None);
    }

    #[test]
    fn null_column_upgraded_by_later_value() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10))).unwrap(); // views NULL
        upsert_traffic_days(
            &c,
            1,
            TrafficKind::Views,
            &traffic_days(&[("2026-08-01", 5, 3)]),
        )
        .unwrap();
        assert_eq!(get_views(&c, 1, "2026-08-01"), (Some(5), Some(3)));
        assert_eq!(get_stars(&c, 1, "2026-08-01"), Some(10)); // disjoint columns untouched
    }

    #[test]
    fn null_incoming_never_clobbers_observed() {
        // Substrate rule 1 NULL-safety proof: NULL means "not observed this
        // run", never "observed as nothing", so it must not reach the column.
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10), prs: Some(2))).unwrap();
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(11), prs: None)).unwrap(); // prs fetch failed this run
        assert_eq!(get_stars(&c, 1, "2026-08-01"), Some(11));
        assert_eq!(get_prs(&c, 1, "2026-08-01"), Some(2)); // NULL did NOT clobber
    }

    #[test]
    fn deltas_scoped_to_window() {
        // referrer rows at -25d and -15d; update_deltas_recent(21) touches
        // only -15d.
        let c = test_conn();
        seed_repo(&c, 1);
        let old = days_ago(25);
        let recent = days_ago(15);
        upsert_referrers(
            &c,
            1,
            &old,
            &[PopularDay {
                name: "google".into(),
                title: None,
                count: 50,
                uniques: 10,
            }],
        )
        .unwrap();
        upsert_referrers(
            &c,
            1,
            &recent,
            &[PopularDay {
                name: "google".into(),
                title: None,
                count: 80,
                uniques: 20,
            }],
        )
        .unwrap();
        update_deltas_recent(&c, 21).unwrap();
        let old_delta: i64 = c
            .query_row(
                "SELECT count_delta FROM repo_referrers WHERE date = ?1",
                [&old],
                |r| r.get(0),
            )
            .unwrap();
        let recent_delta: i64 = c
            .query_row(
                "SELECT count_delta FROM repo_referrers WHERE date = ?1",
                [&recent],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_delta, 0); // untouched — outside window
        assert_eq!(recent_delta, 30); // 80 - 50
    }

    #[test]
    fn delta_window_edge_uses_out_of_window_lag() {
        // referrer count 100 at -22d (outside window), 103 at -20d (inside).
        // update_deltas_recent(21) -> -20d delta == 3, NOT 103 (LAG must see
        // beyond the window).
        let c = test_conn();
        seed_repo(&c, 1);
        let outside = days_ago(22);
        let inside = days_ago(20);
        upsert_referrers(
            &c,
            1,
            &outside,
            &[PopularDay {
                name: "google".into(),
                title: None,
                count: 100,
                uniques: 10,
            }],
        )
        .unwrap();
        upsert_referrers(
            &c,
            1,
            &inside,
            &[PopularDay {
                name: "google".into(),
                title: None,
                count: 103,
                uniques: 12,
            }],
        )
        .unwrap();
        update_deltas_recent(&c, 21).unwrap();
        let delta: i64 = c
            .query_row(
                "SELECT count_delta FROM repo_referrers WHERE date = ?1",
                [&inside],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(delta, 3);
    }

    /// Two rolling 14-day counts at least 14 days apart share no traffic, so
    /// the later one is all new. Both columns, because each has its own guard.
    #[test]
    fn a_delta_across_disjoint_windows_is_the_whole_count() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_referrer(&c, &days_ago(28), "google", 100, 10);
        seed_referrer(&c, &days_ago(14), "google", 130, 12); // 14 days on
        seed_referrer(&c, &days_ago(1), "google", 135, 11); // 13 days on
        update_deltas_recent(&c, 21).unwrap();
        let deltas: Vec<(i64, i64)> = c
            .prepare("SELECT count_delta, uniques_delta FROM repo_referrers ORDER BY date")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        // The first row is outside the update window and keeps its default.
        assert_eq!(deltas, [(0, 0), (130, 12), (5, -1)]);
    }

    #[test]
    fn upsert_paths_monotonic_and_title_kept_on_null() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_paths(
            &c,
            1,
            "2026-08-01",
            &[PopularDay {
                name: "/docs".into(),
                title: Some("Docs".into()),
                count: 10,
                uniques: 5,
            }],
        )
        .unwrap();
        upsert_paths(
            &c,
            1,
            "2026-08-01",
            &[PopularDay {
                name: "/docs".into(),
                title: None,
                count: 3,
                uniques: 8,
            }],
        )
        .unwrap();
        let (title, count, uniques): (Option<String>, i64, i64) = c
            .query_row(
                "SELECT title, count, uniques FROM repo_popular_paths WHERE repo_id = 1 AND path = '/docs'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, Some("Docs".into())); // NULL title didn't clobber
        assert_eq!(count, 10); // MAX(10, 3)
        assert_eq!(uniques, 8); // MAX(5, 8)
    }

    /// One `v1/app.bin` reading, uploaded at `created_at`.
    fn app_bin(count: i64, created_at: Option<&str>) -> [AssetSnapshot; 1] {
        [AssetSnapshot {
            release_tag: "v1".into(),
            asset_name: "app.bin".into(),
            download_count: count,
            created_at: created_at.map(Into::into),
        }]
    }

    /// Every stored `v1/app.bin` row: (date, count, upload time), oldest first.
    fn app_bin_rows(c: &Connection) -> Vec<(String, i64, Option<String>)> {
        c.prepare(
            "SELECT date, download_count, created_at FROM release_assets
             WHERE repo_id = 1 AND release_tag = 'v1' AND asset_name = 'app.bin'
             ORDER BY date",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    const UPLOADED: &str = "2026-07-30T10:00:00Z";

    #[test]
    fn release_assets_upsert_is_monotonic() {
        let c = test_conn();
        seed_repo(&c, 1);
        let up = Some(UPLOADED);
        upsert_release_assets(&c, 1, "2026-08-01", &app_bin(10, up)).unwrap();
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(25, up)).unwrap();
        // re-upsert same day with a lower count — must not regress
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(20, up)).unwrap();
        assert_eq!(
            app_bin_rows(&c),
            [
                ("2026-08-01".to_owned(), 10, up.map(Into::into)),
                ("2026-08-02".to_owned(), 25, up.map(Into::into)),
            ]
        );
    }

    #[test]
    fn a_same_name_reupload_replaces_the_days_reading_rather_than_keeping_the_old_count() {
        // Deleted and uploaded again between two polls of one day: the old
        // asset's 500 belongs to an asset GitHub no longer lists, and a MAX
        // would pin it to the new upload time, where growth reads it as new.
        let c = test_conn();
        seed_repo(&c, 1);
        let new = "2026-08-02T15:00:00Z";
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(500, Some(UPLOADED))).unwrap();
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(3, Some(new))).unwrap();
        assert_eq!(
            app_bin_rows(&c),
            [("2026-08-02".to_owned(), 3, Some(new.to_owned()))]
        );
    }

    #[test]
    fn an_unknown_upload_time_never_erases_a_known_one() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(10, Some(UPLOADED))).unwrap();
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(8, None)).unwrap();
        assert_eq!(
            app_bin_rows(&c),
            [("2026-08-02".to_owned(), 10, Some(UPLOADED.to_owned()))]
        );
    }

    #[test]
    fn writing_an_asset_stamps_its_upload_time_onto_its_earlier_unstamped_rows() {
        // Rows written before watchpost recorded upload times get the asset's
        // time on its next sync; another asset's rows are left alone.
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_release_assets(&c, 1, "2026-08-01", &app_bin(10, None)).unwrap();
        seed_release_asset(&c, "2026-08-01", "v1", "other.bin", 4);
        upsert_release_assets(&c, 1, "2026-08-02", &app_bin(12, Some(UPLOADED))).unwrap();

        let up = Some(UPLOADED.to_owned());
        assert_eq!(
            app_bin_rows(&c),
            [
                ("2026-08-01".to_owned(), 10, up.clone()),
                ("2026-08-02".to_owned(), 12, up),
            ]
        );
        let other: Option<String> = c
            .query_row(
                "SELECT created_at FROM release_assets WHERE asset_name = 'other.bin'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(other, None);
    }

    #[test]
    fn insert_star_history_is_monotonic() {
        let c = test_conn();
        seed_repo(&c, 1);
        insert_star_history(&c, 1, &[("2026-08-01".into(), 100)]).unwrap();
        insert_star_history(&c, 1, &[("2026-08-01".into(), 90)]).unwrap(); // lower, must not win
        assert_eq!(get_stars(&c, 1, "2026-08-01"), Some(100));
    }

    #[test]
    fn star_backfill_never_clobbers_snapshot_total() {
        // Why the two writers cannot share one rule: backfill totals are
        // truncated by the per-cycle page budget, so a blanket last-write-wins
        // would overwrite the true count with a partial one.
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10))).unwrap();
        insert_star_history(&c, 1, &[("2026-08-01".into(), 3)]).unwrap();
        assert_eq!(get_stars(&c, 1, "2026-08-01"), Some(10));
    }

    #[test]
    fn container_pulls_upsert_is_monotonic() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_container_pulls(&c, 1, "2026-08-19", 100).unwrap();
        upsert_container_pulls(&c, 1, "2026-08-19", 90).unwrap();
        let count: i64 = c
            .query_row(
                "SELECT pull_count FROM container_pulls WHERE repo_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 100, "a lower same-day reading must not win");
        upsert_container_pulls(&c, 1, "2026-08-19", 120).unwrap();
        let count: i64 = c
            .query_row(
                "SELECT pull_count FROM container_pulls WHERE repo_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 120);
    }
}
