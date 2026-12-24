//! Release downloads: the running total and what each day gained.

use rusqlite::{Connection, OptionalExtension, params};

// For the doc links only.
#[cfg(doc)]
use super::{dense_series, recent_changes, upsert_release_assets};
use crate::errors::DbError;

/// The release download total on each day repo `?1` had its releases read, for
/// the days `days` picks out of `r`: always a literal from this module, never
/// input.
///
/// A day read with nothing listed totals zero, but only for a repo that has
/// had an asset at some point. For any other the zero is just as true and says
/// nothing: every repo that ships no releases would gain a Downloads tile and
/// a zero in the Downloads column. Such a repo has no rows here at all.
fn release_totals_sql(days: &'static str) -> String {
    format!(
        "SELECT r.date, COALESCE(SUM(a.download_count), 0)
         FROM release_readings r
         LEFT JOIN release_assets a ON a.repo_id = r.repo_id AND a.date = r.date
         WHERE r.repo_id = ?1 AND {days}
           AND EXISTS (SELECT 1 FROM release_assets WHERE repo_id = ?1)
         GROUP BY r.date"
    )
}

/// Per-day total release downloads, dense over the trailing `days` window
/// ending today — the `downloads_total` chart series.
///
/// A day's total is the sum of that day's rows, and a day whose releases were
/// not read carries the previous total. That holds because a day's rows are a
/// complete reading: the collector writes every asset of every release whenever
/// `/releases` answers, and nothing when it does not. An asset missing from a
/// day that was read is one GitHub no longer lists — renamed or deleted — not
/// one that went unread, and a day read with nothing listed is a zero (see
/// [`release_totals_sql`]).
///
/// The rejected alternative carried each `(release_tag, asset_name)` pair
/// forward on its own. GitHub keeps an asset's count across a rename, so that
/// counted a renamed asset once under each name, and it kept a deleted asset in
/// the total for good; either way the total drifted above the figure GitHub
/// reports. Keying rows by GitHub's asset id would survive a rename, but it
/// still keeps deleted assets, needs a migration, and has no ids for the rows
/// already written.
///
/// A day before the first reading is `None`, not zero. A new release's asset raises
/// the total on the day it first appears, which is a genuine step rather than
/// an artefact.
///
/// `days == 0` is an empty range, matching [`dense_series`].
pub fn dense_downloads_total(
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

    // In-window day totals, keyed by date for O(1) lookup while walking the
    // calendar below.
    let mut stmt = conn.prepare(&release_totals_sql("r.date BETWEEN ?2 AND ?3"))?;
    let observed: std::collections::HashMap<String, i64> = stmt
        .query_map(params![repo_id, start_str, end_str], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<Result<_, _>>()?;

    // The pre-window seed: the total of the newest day read before the window
    // opens, `None` for a repo with no earlier reading.
    let mut carried = conn
        .query_row(
            &release_totals_sql(
                "r.date = (SELECT MAX(date) FROM release_readings
                           WHERE repo_id = ?1 AND date < ?2)",
            ),
            params![repo_id, start_str],
            |r| r.get::<_, i64>(1),
        )
        .optional()?;

    let mut out = Vec::with_capacity(days as usize);
    for offset in 0..i64::from(days) {
        let date = (start + chrono::Duration::days(offset)).to_string();
        if let Some(total) = observed.get(&date) {
            carried = Some(*total);
        }
        out.push((date, carried));
    }
    Ok(out)
}

/// The downloads each release-asset reading gained, as three CTEs ending in
/// `asset_gains(repo_id, date, gained)`: the one arithmetic behind both the
/// downloads in [`recent_changes`] and [`dense_downloads_gained`]. Each caller
/// once spelled it out itself, and the two drifted: the feed summed raw
/// differences, so a fallen count read as negative downloads, while the badges
/// clamped it.
///
/// Gains are reported from the day bound to `?1` on. `rows` is what to read
/// for them: a `FROM` body binding `release_assets` as `a`, always a literal
/// from this module and never input.
///
/// Not the movement of the repo's total. That total is GitHub's own sum, so it
/// drops when a release leaves the repo — deleted, or moved to another repo
/// whose re-uploaded assets start again from zero — and growth measured across
/// the drop read as minus every download the release ever had, burying the
/// real ones. Each reading instead adds what its asset gained, by the first of
/// three rules that applies:
///
/// - **An asset uploaded since the repo's previous reading adds its whole
///   count**, because it started from zero. "Since" is measured against the
///   previous reading *day*: a day's row is that day's last reading, so a
///   release published at 09:00 is first read with everything it collected
///   until midnight, and treating that as a baseline lost a new release's
///   whole first day, usually its biggest. A read that listed nothing is a
///   reading like any other, so a repo's first release is new against it. With
///   no previous reading (the repo's first) only an asset uploaded that same
///   day counts.
/// - **The same asset adds what it gained since its previous reading**: the
///   newest earlier one under its name whose upload time matches, or is not
///   known on either side. A name alone is not an asset: delete `latest.apk`
///   at 100 and rename `app-2.apk`, at 300, to `latest.apk`, and matching by
///   name reported 200 downloads nobody made. Clamped at zero: GitHub's
///   counter never falls, so a fall is an asset deleted and uploaded again
///   under the same name before watchpost knew upload times.
/// - **Anything else adds nothing.** An older asset's first reading is a
///   baseline: the first sync of a repo with years of releases is not a day
///   of downloads. A renamed asset lands here too, because GitHub keeps its
///   upload time, so it is not first seen under the new name. An asset that
///   leaves adds nothing, because nobody un-downloaded it.
///
/// "First seen" is the first day any row of the repo carried the asset's
/// upload time, not the first row under its name. Rows written before
/// watchpost recorded upload times are stamped with the time later (see
/// [`upsert_release_assets`]), so an asset deleted and re-uploaded under the
/// same name back then gives its old rows the new asset's time; the upper
/// bound, never counting a row dated before its own upload, keeps those rows
/// on the second rule. A row with no upload time can only take the second
/// rule or the third.
///
/// Rejected: counting an asset in full only when it was uploaded on its
/// reading's own day. That misses an upload after the day's last reading,
/// first read the next day, which on the hourly default is every upload
/// between 23:05 and midnight UTC and on a daily schedule nearly all of them.
/// GitHub's asset id was the other candidate: it survives a rename, but it
/// cannot say whether an asset started from zero, and the rows already
/// written have none. The cost that remains: an asset first listed more than
/// a reading day after its upload, such as a draft the token cannot see that
/// is published later, still counts its first reading as a baseline.
///
/// One over-count is known and accepted. An asset renamed away and later back
/// is measured from its last reading under the first name, so what it gained
/// under the second is counted there and again on its return: `x` at 100, `y`
/// at 100 then 150, `x` at 160 adds 110 for 60 downloads. Matching readings by
/// upload time across names would mix up assets uploaded in the same second,
/// which one CI upload does to a whole release.
///
/// `rows` must reach back past `?1` to each repo's previous reading day, or the
/// window's first day would read as every asset's first and its whole level as
/// a gain. It need not reach further. An asset missing from that one reading
/// has an older predecessor, which `readings` seeks through
/// `idx_assets_series`; reading only that far without the seek counted such an
/// asset's return as a baseline in the feed while the badges, which read all
/// history, counted its gain. "First seen" needs no such lookup, because the
/// first rule accepts no upload older than the previous reading day. Only a
/// row stamped with an upload time later than its own day can escape that, and
/// there the shorter read is the one that recognises the new upload.
pub(super) fn asset_gains_cte(rows: &'static str) -> String {
    format!(
        "seen AS (
             SELECT a.repo_id, a.date, a.release_tag, a.asset_name,
                    a.download_count AS v, a.created_at,
                    CASE WHEN COALESCE(a.created_at = LAG(a.created_at) OVER w, 1)
                         THEN LAG(a.download_count) OVER w END AS prev,
                    MIN(a.date) OVER (PARTITION BY a.repo_id, a.created_at) AS first_seen
             FROM {rows}
             WINDOW w AS (
                 PARTITION BY a.repo_id, a.release_tag, a.asset_name ORDER BY a.date)
         ),
         readings AS (
             SELECT repo_id, date, v, created_at, first_seen,
                    COALESCE(prev, (
                        SELECT p.download_count FROM release_assets p
                        WHERE p.repo_id = seen.repo_id AND p.release_tag = seen.release_tag
                          AND p.asset_name = seen.asset_name AND p.date < seen.date
                          AND COALESCE(p.created_at = seen.created_at, 1)
                        ORDER BY p.date DESC LIMIT 1
                    )) AS prev
             FROM seen
             WHERE date >= ?1
         ),
         asset_gains AS (
             SELECT repo_id, date,
                    CASE
                        WHEN first_seen = date
                         AND date(created_at) BETWEEN COALESCE(
                                 (SELECT MAX(p.date) FROM release_readings p
                                  WHERE p.repo_id = readings.repo_id AND p.date < readings.date),
                                 date)
                             AND date
                        THEN v
                        WHEN prev IS NOT NULL THEN MAX(v - prev, 0)
                        ELSE 0
                    END AS gained
             FROM readings
         )"
    )
}

/// Release downloads gained on each day, dense over the trailing `days` window
/// ending today: what the downloads growth badges add up. Each day is what its
/// assets gained, by [`asset_gains_cte`]'s arithmetic, which [`recent_changes`]
/// shares.
///
/// Not [`dense_downloads_total`]'s movement: that total drops when a release
/// leaves the repo, and growth measured across the drop read as minus every
/// download the release ever had.
///
/// Each day's own gain, not a running level. A level opens at what the first
/// reading gained, and growth measured from there subtracted a first release's
/// whole first day, which the feed did count. A day with no reading is `None`:
/// what was gained on it is not known, and it is counted on the day of the next
/// reading. A day read with nothing listed gained zero, for a repo that has had
/// an asset (see [`release_totals_sql`]). `days == 0` is an empty range, matching [`dense_series`].
pub fn dense_downloads_gained(
    conn: &Connection,
    repo_id: i64,
    days: u32,
) -> Result<Vec<(String, Option<i64>)>, DbError> {
    if days == 0 {
        return Ok(Vec::new());
    }
    let today = chrono::Utc::now().date_naive();
    let start = today - chrono::Duration::days(i64::from(days) - 1);

    // The whole history, because the page's window is all of it.
    let mut stmt = conn.prepare(&format!(
        "WITH {}
         SELECT date, SUM(gained) FROM (
             SELECT date, gained FROM asset_gains
             UNION ALL
             SELECT date, 0 FROM release_readings
             WHERE repo_id = ?2 AND date >= ?1
               AND EXISTS (SELECT 1 FROM release_assets WHERE repo_id = ?2)
         )
         GROUP BY date",
        asset_gains_cte("release_assets a WHERE a.repo_id = ?2")
    ))?;
    let observed: std::collections::HashMap<String, i64> = stmt
        .query_map(params![start.to_string(), repo_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<Result<_, _>>()?;

    let mut out = Vec::with_capacity(days as usize);
    for offset in 0..i64::from(days) {
        let date = (start + chrono::Duration::days(offset)).to_string();
        let gained = observed.get(&date).copied();
        out.push((date, gained));
    }
    Ok(out)
}

/// Release downloads to date: the sum over the newest day read.
///
/// Not `SUM(download_count)` over the table — that adds every day's snapshot of
/// the same cumulative counter and reports a number several times the truth.
/// Not each asset's newest row either: a day's rows are a complete reading (see
/// [`dense_downloads_total`]), so an asset absent from the newest day was
/// renamed or deleted on GitHub, and carrying its last row counted a renamed
/// asset once under each name. This is the value [`dense_downloads_total`]
/// carries into its last day, which is what makes this figure and the last
/// point of that chart the same number by construction rather than by
/// agreement.
///
/// `None` for a repo that has never had an asset, zero for one whose last
/// release was deleted (see [`release_totals_sql`]).
pub fn latest_downloads_total(conn: &Connection, repo_id: i64) -> Result<Option<i64>, DbError> {
    Ok(conn
        .query_row(
            &release_totals_sql(
                "r.date = (SELECT MAX(date) FROM release_readings WHERE repo_id = ?1)",
            ),
            params![repo_id],
            |r| r.get::<_, i64>(1),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{
        at, count_rows, days_ago, deltas_on, seed_asset, seed_release_asset, seed_repo,
        seed_tracked_repo, seed_uploaded_asset, test_conn, values,
    };
    use crate::db::queries::{recent_changes, upsert_release_assets};
    use crate::types::{AssetSnapshot, ChangeMetric};

    #[test]
    fn downloads_total_sums_each_day_and_carries_across_gaps() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_asset(&c, 1, &days_ago(3), "a.bin", 10);
        seed_asset(&c, 1, &days_ago(1), "b.bin", 5);
        seed_asset(&c, 1, &days_ago(1), "a.bin", 12);
        let rows = dense_downloads_total(&c, 1, 5).unwrap();
        // -4d: nothing observed yet; -2d: no read that day, so -3d's 10
        // stands; -1d onwards: both assets.
        assert_eq!(
            values(&rows),
            vec![None, Some(10), Some(10), Some(17), Some(17)]
        );
    }

    #[test]
    fn downloads_total_counts_a_renamed_asset_once() {
        let c = test_conn();
        seed_repo(&c, 1);
        // GitHub keeps an asset's count across a rename, so the new name
        // arrives already holding the old name's downloads.
        seed_asset(&c, 1, &days_ago(3), "app-release.apk", 16);
        seed_asset(&c, 1, &days_ago(2), "app-1.0.0.apk", 16);
        let rows = dense_downloads_total(&c, 1, 5).unwrap();
        assert_eq!(
            values(&rows),
            vec![None, Some(16), Some(16), Some(16), Some(16)]
        );
    }

    #[test]
    fn downloads_gained_adds_what_each_asset_gained_since_its_last_reading() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_release_asset(&c, &days_ago(3), "v1", "a.bin", 10);
        seed_release_asset(&c, &days_ago(2), "v1", "a.bin", 12);
        seed_release_asset(&c, &days_ago(2), "v2", "b.bin", 5);
        seed_release_asset(&c, &days_ago(1), "v1", "a.bin", 15);
        seed_release_asset(&c, &days_ago(1), "v2", "b.bin", 9);
        let rows = dense_downloads_gained(&c, 1, 5).unwrap();
        // -3d: the first reading is the baseline, not growth. -2d: a.bin +2,
        // b.bin's first reading adds nothing. -1d: +3 and +4.
        assert_eq!(values(&rows), vec![None, Some(0), Some(2), Some(7), None]);
    }

    #[test]
    fn downloads_gained_ignores_a_release_that_leaves() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_release_asset(&c, &days_ago(3), "resources", "data.zip", 1000);
        seed_release_asset(&c, &days_ago(3), "v2", "app.bin", 10);
        seed_release_asset(&c, &days_ago(1), "v2", "app.bin", 15);
        let rows = dense_downloads_gained(&c, 1, 5).unwrap();
        // The total falls by 995 at -1d, but nobody un-downloaded anything:
        // the five new downloads are the growth.
        assert_eq!(values(&rows), vec![None, Some(0), None, Some(5), None]);
    }

    #[test]
    fn downloads_gained_counts_a_rename_as_nothing() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_release_asset(&c, &days_ago(3), "v1", "app-release.apk", 16);
        seed_release_asset(&c, &days_ago(2), "v1", "app-1.0.0.apk", 16);
        seed_release_asset(&c, &days_ago(1), "v1", "app-1.0.0.apk", 18);
        let rows = dense_downloads_gained(&c, 1, 5).unwrap();
        assert_eq!(values(&rows), vec![None, Some(0), Some(0), Some(2), None]);
    }

    #[test]
    fn downloads_gained_counts_a_rename_the_day_after_upload_once() {
        // Uploaded at -3 and counted in full there; renamed at -2, it keeps
        // its upload time, so it is not "first seen" again under the new
        // name, which would count the same 16 twice.
        let c = test_conn();
        seed_repo(&c, 1);
        let old = at(&days_ago(30), "10:00");
        let up = at(&days_ago(3), "09:00");
        seed_uploaded_asset(&c, &days_ago(4), "v0", "old.bin", 5, Some(&old));
        seed_uploaded_asset(&c, &days_ago(3), "v1", "app-release.apk", 16, Some(&up));
        seed_uploaded_asset(&c, &days_ago(2), "v1", "app-1.0.0.apk", 16, Some(&up));
        seed_uploaded_asset(&c, &days_ago(1), "v1", "app-1.0.0.apk", 18, Some(&up));
        let rows = dense_downloads_gained(&c, 1, 5).unwrap();
        assert_eq!(
            values(&rows),
            vec![Some(0), Some(16), Some(0), Some(2), None]
        );
    }

    #[test]
    fn downloads_gained_counts_a_same_name_reupload_from_zero() {
        let c = test_conn();
        seed_repo(&c, 1);
        // Deleted and uploaded again: a new asset whose counter restarts, and
        // its first 3 downloads are growth like any new upload's.
        let old = at(&days_ago(30), "10:00");
        let new = at(&days_ago(2), "10:00");
        seed_uploaded_asset(&c, &days_ago(3), "v1", "app.bin", 50, Some(&old));
        seed_uploaded_asset(&c, &days_ago(2), "v1", "app.bin", 3, Some(&new));
        seed_uploaded_asset(&c, &days_ago(1), "v1", "app.bin", 6, Some(&new));
        let rows = dense_downloads_gained(&c, 1, 5).unwrap();
        assert_eq!(values(&rows), vec![None, Some(0), Some(3), Some(3), None]);
    }

    #[test]
    fn an_asset_renamed_onto_another_assets_old_name_gains_nothing() {
        // `latest.apk` is deleted and `app-2.apk` renamed to take its name.
        // Nobody downloaded anything, so 300 is not "200 more than 100".
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let one = at(&days_ago(30), "10:00");
        let two = at(&days_ago(20), "10:00");
        seed_uploaded_asset(&c, &days_ago(4), "v1", "latest.apk", 100, Some(&one));
        seed_uploaded_asset(&c, &days_ago(4), "v1", "app-2.apk", 300, Some(&two));
        seed_uploaded_asset(&c, &days_ago(2), "v1", "latest.apk", 300, Some(&two));
        seed_uploaded_asset(&c, &days_ago(1), "v1", "latest.apk", 305, Some(&two));

        let rows = dense_downloads_gained(&c, 1, 5).unwrap();
        assert_eq!(values(&rows), vec![Some(0), None, Some(0), Some(5), None]);
        // The feed reads only from the reading before its window, so a short
        // one finds the other asset's row by the seek rather than the `LAG`.
        for days in [7, 3, 2] {
            let feed = recent_changes(&c, days, 20).unwrap();
            assert!(deltas_on(&feed, &days_ago(2)).is_empty(), "{feed:?}");
            assert_eq!(
                deltas_on(&feed, &days_ago(1)),
                vec![(ChangeMetric::Downloads, 5)]
            );
        }
    }

    #[test]
    fn the_seek_past_the_window_ignores_another_assets_reading_too() {
        // `latest.apk` belonged to the first asset at -6, is absent from the
        // last reading before the window, and comes back as the second one.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let one = at(&days_ago(30), "10:00");
        let two = at(&days_ago(20), "10:00");
        seed_uploaded_asset(&c, &days_ago(6), "v1", "latest.apk", 100, Some(&one));
        seed_uploaded_asset(&c, &days_ago(4), "v1", "app-2.apk", 300, Some(&two));
        seed_uploaded_asset(&c, &days_ago(1), "v1", "latest.apk", 300, Some(&two));

        assert!(recent_changes(&c, 3, 20).unwrap().is_empty());
        let gained = dense_downloads_gained(&c, 1, 3).unwrap();
        assert_eq!(values(&gained), vec![None, Some(0), None]);
    }

    #[test]
    fn a_repos_first_reading_counts_only_the_assets_uploaded_that_day() {
        // A first sync of a repo with old releases is a reading, not a day of
        // downloads; a release published that same day did collect its 3.
        let c = test_conn();
        seed_repo(&c, 1);
        let day = days_ago(1);
        let old = at(&days_ago(30), "10:00");
        seed_uploaded_asset(&c, &day, "v1", "old.bin", 400, Some(&old));
        seed_uploaded_asset(&c, &day, "v2", "new.bin", 3, Some(&at(&day, "08:00")));
        let rows = dense_downloads_gained(&c, 1, 3).unwrap();
        assert_eq!(values(&rows), vec![None, Some(3), None]);
    }

    #[test]
    fn downloads_gained_reads_the_windows_first_gain_against_the_reading_before_it() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_release_asset(&c, &days_ago(9), "v1", "a.bin", 10);
        seed_release_asset(&c, &days_ago(6), "v1", "a.bin", 14);
        seed_release_asset(&c, &days_ago(1), "v1", "a.bin", 20);
        let rows = dense_downloads_gained(&c, 1, 3).unwrap();
        // Six since the reading four days before the window opened, not 20.
        assert_eq!(values(&rows), vec![None, Some(6), None]);
        assert!(dense_downloads_gained(&c, 1, 0).unwrap().is_empty());
    }

    #[test]
    fn downloads_total_ignores_other_repos_and_zero_windows() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_repo(&c, 2);
        seed_asset(&c, 2, &days_ago(1), "a.bin", 99);
        let rows = dense_downloads_total(&c, 1, 3).unwrap();
        assert!(rows.iter().all(|(_, v)| v.is_none()), "{rows:?}");
        assert!(dense_downloads_total(&c, 1, 0).unwrap().is_empty());
    }

    /// One asset under a named release tag, for the cases that care which
    /// group a row belongs to. [`seed_asset`] hardcodes `v1`.
    fn seed_tagged_asset(conn: &Connection, repo_id: i64, date: &str, tag: &str, count: i64) {
        upsert_release_assets(
            conn,
            repo_id,
            date,
            &[AssetSnapshot {
                release_tag: tag.into(),
                asset_name: "app.tar".into(),
                download_count: count,
                created_at: None,
            }],
        )
        .unwrap();
    }

    #[test]
    fn latest_downloads_total_sums_the_newest_snapshot() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        for (day, one, two) in [(3, 10, 100), (2, 12, 100), (1, 15, 140)] {
            seed_asset(&c, 1, &days_ago(day), "a.tar", one);
            seed_asset(&c, 1, &days_ago(day), "b.tar", two);
        }

        // 15 + 140, not the 377 a bare SUM over six cumulative snapshots gives.
        assert_eq!(latest_downloads_total(&c, 1).unwrap(), Some(155));
    }

    #[test]
    fn latest_downloads_total_counts_a_renamed_asset_once() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        seed_asset(&c, 1, &days_ago(3), "app-release.apk", 16);
        seed_asset(&c, 1, &days_ago(2), "app-1.0.0.apk", 16);

        // One asset under two names, not 32 downloads.
        assert_eq!(latest_downloads_total(&c, 1).unwrap(), Some(16));
    }

    #[test]
    fn latest_downloads_total_drops_an_asset_github_no_longer_lists() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        seed_tagged_asset(&c, 1, &days_ago(9), "v1", 500);
        seed_tagged_asset(&c, 1, &days_ago(1), "v2", 4);

        // Every read lists every asset, so v1 missing from the newest day
        // means GitHub deleted it, and GitHub's own total no longer has it.
        assert_eq!(latest_downloads_total(&c, 1).unwrap(), Some(4));
    }

    #[test]
    fn latest_downloads_total_is_none_without_releases() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        // An empty cell, not a confident zero.
        assert_eq!(latest_downloads_total(&c, 1).unwrap(), None);
        // Reading the empty list does not change that: a repo that has never
        // shipped an asset has no Downloads figure anywhere.
        upsert_release_assets(&c, 1, &days_ago(2), &[]).unwrap();
        upsert_release_assets(&c, 1, &days_ago(1), &[]).unwrap();
        assert_eq!(latest_downloads_total(&c, 1).unwrap(), None);
        assert_eq!(values(&dense_downloads_total(&c, 1, 3).unwrap()), [None; 3]);
        assert_eq!(
            values(&dense_downloads_gained(&c, 1, 3).unwrap()),
            [None; 3]
        );
        assert!(recent_changes(&c, 7, 20).unwrap().is_empty());
    }

    #[test]
    fn deleting_the_last_release_takes_its_downloads_off_the_total() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        seed_asset(&c, 1, &days_ago(5), "app.bin", 495);
        seed_asset(&c, 1, &days_ago(4), "app.bin", 500);
        // -3d: not read, so 500 stands. -2d on: read, and nothing is listed.
        for day in [2, 1] {
            upsert_release_assets(&c, 1, &days_ago(day), &[]).unwrap();
        }

        assert_eq!(latest_downloads_total(&c, 1).unwrap(), Some(0));
        assert_eq!(
            values(&dense_downloads_total(&c, 1, 5).unwrap()),
            [500, 500, 0, 0, 0].map(Some)
        );
        // Carried into a window that opens after the deletion, too.
        assert_eq!(values(&dense_downloads_total(&c, 1, 1).unwrap()), [Some(0)]);
        // Nobody un-downloaded anything, and the two empty reads are readings.
        assert_eq!(
            values(&dense_downloads_gained(&c, 1, 5).unwrap()),
            [Some(5), None, Some(0), Some(0), None]
        );
        let feed = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(feed.len(), 1, "{feed:?}");
        assert_eq!(
            deltas_on(&feed, &days_ago(4)),
            vec![(ChangeMetric::Downloads, 5)]
        );
    }

    #[test]
    fn a_first_release_read_the_day_after_its_upload_counts_in_full() {
        // The list was read, empty, at -2. The release went up later that day
        // and is first read at -1, holding nothing but new downloads.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_release_assets(&c, 1, &days_ago(2), &[]).unwrap();
        let up = at(&days_ago(2), "23:30");
        seed_uploaded_asset(&c, &days_ago(1), "v1", "app.bin", 80, Some(&up));

        assert_eq!(
            values(&dense_downloads_gained(&c, 1, 3).unwrap()),
            [Some(0), Some(80), None]
        );
        // The empty read is an observed zero, so the line rises from it.
        assert_eq!(
            values(&dense_downloads_total(&c, 1, 4).unwrap()),
            [None, Some(0), Some(80), Some(80)]
        );
        // The window that opens on the release's day reads the same day before.
        for days in [7, 2] {
            assert_eq!(
                deltas_on(&recent_changes(&c, days, 20).unwrap(), &days_ago(1)),
                vec![(ChangeMetric::Downloads, 80)]
            );
        }
    }

    #[test]
    fn an_older_asset_first_listed_after_an_empty_read_is_still_a_baseline() {
        // Uploaded weeks before the empty read: a draft published late, or a
        // repo made visible again. Its count was not collected since then.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_release_assets(&c, 1, &days_ago(2), &[]).unwrap();
        let up = at(&days_ago(20), "10:00");
        seed_uploaded_asset(&c, &days_ago(1), "v1", "app.bin", 80, Some(&up));

        assert_eq!(
            values(&dense_downloads_gained(&c, 1, 3).unwrap()),
            [Some(0), Some(0), None]
        );
    }

    #[test]
    fn reading_the_releases_twice_in_a_day_records_one_reading_and_counts_once() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let up = at(&days_ago(1), "10:00");
        upsert_release_assets(&c, 1, &days_ago(2), &[]).unwrap();
        // Empty at first, then a release, then the same release again.
        upsert_release_assets(&c, 1, &days_ago(1), &[]).unwrap();
        for n in [30, 40] {
            seed_uploaded_asset(&c, &days_ago(1), "v1", "app.bin", n, Some(&up));
        }

        assert_eq!(count_rows(&c, "release_readings"), 2);
        assert_eq!(latest_downloads_total(&c, 1).unwrap(), Some(40));
        assert_eq!(
            values(&dense_downloads_gained(&c, 1, 3).unwrap()),
            [Some(0), Some(40), None]
        );
    }
}
