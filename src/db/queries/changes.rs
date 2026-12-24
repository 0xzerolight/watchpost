//! The feed of what moved on each day, across every tracked repo.

use rusqlite::{Connection, params};

use super::asset_gains_cte;
// For the doc links only.
#[cfg(doc)]
use super::{dense_series, update_deltas_table};
use crate::errors::DbError;
#[cfg(doc)]
use crate::types::Metric;
use crate::types::{ChangeMetric, RepoChange};

/// The five `repo_stats` columns a day-over-day difference means something
/// for. Literals, spliced into SQL below — never caller input.
const CHANGE_STAT_COLUMNS: [ChangeMetric; 5] = [
    ChangeMetric::Stars,
    ChangeMetric::Forks,
    ChangeMetric::Watchers,
    ChangeMetric::Issues,
    ChangeMetric::Prs,
];

/// What moved, per tracked repo per UTC day, over the trailing `days` window,
/// newest day first and capped at `limit` rows.
///
/// The dashboard shows levels — 41 stars, 3 forks — so noticing that three
/// stars arrived yesterday otherwise means having memorised the old number.
/// This is the difference the database has always held and nothing surfaced.
///
/// Four rules decide what counts as a change:
///
/// * **The predecessor is the last *observed* value, not the previous
///   calendar day.** Each `WHERE <col> IS NOT NULL` runs before its `LAG`
///   (SQLite evaluates `WHERE` ahead of the window functions), so a repo
///   synced Monday and Thursday reports one change on Thursday rather than a
///   phantom pair. `dense_series` renders the same gap as a flat line for
///   exactly this reason.
/// * **A first observation is not a change.** `prev IS NULL` rows are dropped:
///   the first sync of a 400-star repo is a reading, and reporting it as
///   "+400 stars" would open every fresh install with a fiction.
/// * **Zero deltas are not entries**, so a quiet day produces no row at all
///   rather than a row of noughts.
/// * **The four traffic columns are excluded.** They are per-day rates — the
///   day's value already is the change — which is the snapshot-versus-rate
///   split [`Metric::carries_forward`] draws, seen from the other side.
///
/// Downloads are the sum of what each release asset gained, by
/// [`asset_gains_cte`], the arithmetic the downloads growth badges share, so
/// the feed and the badges never disagree about a day. They are the one
/// exception to the first-observation rule: an asset uploaded since the
/// repo's previous reading started from zero, so its first reading is all
/// downloads, and a new release's first day appears on that day.
///
/// The `days` filter sits outside the `LAG`, never before it. Filtering first
/// would strip the predecessor of the window's first row and turn a level into
/// a delta — the fake-spike-at-the-window-edge trap [`update_deltas_table`]
/// documents at length. That one can bound its CTE by doubling the window
/// because its rows are a rolling 14-day count; these are running totals with
/// no such horizon. The stats and pulls branches read full history, one row
/// per repo per day. Release assets are a row per asset per day, enough to
/// hold the one connection for seconds, so that branch starts each repo at its
/// last reading before the window and [`asset_gains_cte`] looks any older
/// predecessor up.
///
/// `days == 0` is an empty range, not "all time" — matching [`dense_series`].
pub fn recent_changes(
    conn: &Connection,
    days: u32,
    limit: usize,
) -> Result<Vec<RepoChange>, DbError> {
    use std::collections::HashMap;

    if days == 0 || limit == 0 {
        return Ok(Vec::new());
    }
    let today = chrono::Utc::now().date_naive();
    let start = (today - chrono::Duration::days(i64::from(days) - 1)).to_string();

    // (repo_id, date) -> (name, deltas). Grouped here rather than in SQL: the
    // three sources have different shapes and only agree once they are five
    // columns wide.
    type Grouped = HashMap<(i64, String), (String, Vec<(ChangeMetric, i64)>)>;
    let mut grouped: Grouped = HashMap::new();
    let mut collect = |sql: &str| -> Result<(), DbError> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![start], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (repo_id, name, date, tag, delta) = row?;
            // An unknown tag cannot happen — every one is a literal from this
            // module — so a mismatch is a bug here, not bad data, and dropping
            // the row is the containable answer.
            let Some(metric) = ChangeMetric::from_tag(&tag) else {
                continue;
            };
            grouped
                .entry((repo_id, date))
                .or_insert_with(|| (name, Vec::new()))
                .1
                .push((metric, delta));
        }
        Ok(())
    };

    // repo_stats: one UNION ALL branch per column, each with its own LAG.
    let branches = CHANGE_STAT_COLUMNS
        .iter()
        .map(|m| {
            let col = m.tag();
            format!(
                "SELECT repo_id, date, '{col}' AS metric, {col} AS v,
                        LAG({col}) OVER (PARTITION BY repo_id ORDER BY date) AS prev
                 FROM repo_stats WHERE {col} IS NOT NULL"
            )
        })
        .collect::<Vec<_>>()
        .join("\n             UNION ALL\n             ");
    collect(&format!(
        "WITH obs AS (
             {branches}
         )
         SELECT o.repo_id, r.name, o.date, o.metric, o.v - o.prev
         FROM obs o JOIN repos r ON r.id = o.repo_id
         WHERE r.tracked = 1 AND r.hidden = 0
           AND o.prev IS NOT NULL AND o.v <> o.prev AND o.date >= ?1"
    ))?;

    // container_pulls: one cumulative value per repo per day.
    collect(
        "WITH obs AS (
             SELECT repo_id, date, pull_count AS v,
                    LAG(pull_count) OVER (PARTITION BY repo_id ORDER BY date) AS prev
             FROM container_pulls
         )
         SELECT o.repo_id, r.name, o.date, 'pulls', o.v - o.prev
         FROM obs o JOIN repos r ON r.id = o.repo_id
         WHERE r.tracked = 1 AND r.hidden = 0
           AND o.prev IS NOT NULL AND o.v <> o.prev AND o.date >= ?1",
    )?;

    // release_assets: what each asset gained, summed per repo per day by the
    // arithmetic the downloads growth badges share. Only the sum is a fact
    // about the repo, so the `HAVING` drops a day where no asset gained.
    collect(&format!(
        "WITH {}
         SELECT g.repo_id, r.name, g.date, 'downloads', SUM(g.gained) AS delta
         FROM asset_gains g JOIN repos r ON r.id = g.repo_id
         GROUP BY g.repo_id, r.name, g.date
         HAVING delta <> 0",
        asset_gains_cte(
            "repos t
             JOIN release_assets a ON a.repo_id = t.id
              AND a.date >= COALESCE(
                      (SELECT MAX(b.date) FROM release_readings b
                       WHERE b.repo_id = t.id AND b.date < ?1),
                      ?1)
             WHERE t.tracked = 1 AND t.hidden = 0"
        )
    ))?;

    let mut out: Vec<RepoChange> = grouped
        .into_iter()
        .map(|((repo_id, date), (name, mut deltas))| {
            deltas.sort_by_key(|(metric, _)| *metric);
            RepoChange {
                repo_id,
                name,
                date,
                deltas,
            }
        })
        .collect();
    // Newest day first, then by name so a day with several repos is stable.
    out.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.name.cmp(&b.name)));
    out.truncate(limit);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{
        at, days_ago, deltas_on, seed_release_asset, seed_repo, seed_tracked_repo,
        seed_uploaded_asset, snap, test_conn, traffic_days, values,
    };
    use crate::db::queries::{
        dense_downloads_gained, mark_hidden, upsert_container_pulls, upsert_release_assets,
        upsert_stats, upsert_traffic_days,
    };
    use crate::types::{AssetSnapshot, StatSnapshot, TrafficKind};

    #[test]
    fn a_change_reports_the_delta_not_the_level() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(40))).unwrap();
        upsert_stats(&c, 1, &days_ago(1), &snap!(stars: Some(43))).unwrap();

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].name, "owner/repo1");
        assert_eq!(rows[0].date, days_ago(1));
        assert_eq!(rows[0].deltas, vec![(ChangeMetric::Stars, 3)]);
    }

    #[test]
    fn a_first_observation_is_not_a_change() {
        // The first sync of a 400-star repo is a reading, not news. Without
        // this the feed opens with a fictional "+400 stars".
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(1), &snap!(stars: Some(400))).unwrap();

        assert!(recent_changes(&c, 7, 20).unwrap().is_empty());
    }

    #[test]
    fn an_unchanged_counter_is_not_a_change() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(40))).unwrap();
        upsert_stats(&c, 1, &days_ago(1), &snap!(stars: Some(40))).unwrap();

        assert!(recent_changes(&c, 7, 20).unwrap().is_empty());
    }

    #[test]
    fn a_gap_compares_against_the_last_observed_day() {
        // Synced 10 days ago and again 2 days ago: one change on the day the
        // second observation landed, not a phantom on every day between.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(10), &snap!(stars: Some(40))).unwrap();
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(43))).unwrap();

        let rows = recent_changes(&c, 14, 20).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].date, days_ago(2));
        assert_eq!(rows[0].deltas, vec![(ChangeMetric::Stars, 3)]);
    }

    #[test]
    fn a_fall_is_reported() {
        // Closing issues is the useful half of an issue tracker.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(2), &snap!(issues: Some(5))).unwrap();
        upsert_stats(&c, 1, &days_ago(1), &snap!(issues: Some(3))).unwrap();

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(rows[0].deltas, vec![(ChangeMetric::Issues, -2)]);
    }

    #[test]
    fn the_window_edge_reads_its_predecessor_from_outside_the_window() {
        // 40 stars at -20d (outside a 7-day window), 43 at -3d (inside). The
        // LAG must reach past the window edge or the first in-window row reads
        // as "+43 stars" — the same trap `update_deltas_recent` documents.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(20), &snap!(stars: Some(40))).unwrap();
        upsert_stats(&c, 1, &days_ago(3), &snap!(stars: Some(43))).unwrap();

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].deltas, vec![(ChangeMetric::Stars, 3)]);
    }

    #[test]
    fn rate_metrics_never_appear() {
        // Views and clones are per-day rates: the day's value already is the
        // change, so a difference between two of them describes nothing.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_traffic_days(
            &c,
            1,
            TrafficKind::Views,
            &traffic_days(&[(&days_ago(2), 10, 5), (&days_ago(1), 90, 40)]),
        )
        .unwrap();
        upsert_traffic_days(
            &c,
            1,
            TrafficKind::Clones,
            &traffic_days(&[(&days_ago(2), 3, 2), (&days_ago(1), 11, 7)]),
        )
        .unwrap();

        assert!(recent_changes(&c, 7, 20).unwrap().is_empty());
    }

    #[test]
    fn everything_that_moved_on_one_day_is_one_row_in_metric_order() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let before = days_ago(2);
        let after = days_ago(1);
        upsert_stats(
            &c,
            1,
            &before,
            &snap!(stars: Some(40), forks: Some(2), issues: Some(5)),
        )
        .unwrap();
        upsert_stats(
            &c,
            1,
            &after,
            &snap!(stars: Some(43), forks: Some(2), issues: Some(4)),
        )
        .unwrap();
        upsert_container_pulls(&c, 1, &before, 100).unwrap();
        upsert_container_pulls(&c, 1, &after, 142).unwrap();

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        // Declaration order of ChangeMetric, and forks (unchanged) absent.
        assert_eq!(
            rows[0].deltas,
            vec![
                (ChangeMetric::Stars, 3),
                (ChangeMetric::Issues, -1),
                (ChangeMetric::ContainerPulls, 42),
            ]
        );
    }

    #[test]
    fn download_deltas_sum_the_assets_that_moved() {
        // Two assets under one tag; only the sum is a fact about the repo.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let before = days_ago(2);
        let after = days_ago(1);
        let assets = |linux: i64, mac: i64| {
            vec![
                AssetSnapshot {
                    release_tag: "v1".into(),
                    asset_name: "linux".into(),
                    download_count: linux,
                    created_at: None,
                },
                AssetSnapshot {
                    release_tag: "v1".into(),
                    asset_name: "mac".into(),
                    download_count: mac,
                    created_at: None,
                },
            ]
        };
        upsert_release_assets(&c, 1, &before, &assets(10, 5)).unwrap();
        upsert_release_assets(&c, 1, &after, &assets(40, 17)).unwrap();

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(
            deltas_on(&rows, &after),
            vec![(ChangeMetric::Downloads, 42)]
        );
    }

    #[test]
    fn a_new_release_counts_its_first_day_in_the_feed() {
        // anki_miner, 2026-10-10: v3.8.0 went up at 08:54 UTC and its six
        // assets held 11 downloads by the day's last reading. With v3.7.0's
        // 5 the repo gained 16 that day; the feed used to show 5, because a
        // day's row is its last reading and a first reading was a baseline.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let (before, day) = (days_ago(2), days_ago(1));
        let old = at(&days_ago(30), "11:08");
        let new = at(&day, "08:54");
        let exe = "AnkiMiner-3.7.0-Windows-x86_64-Setup.exe";
        seed_uploaded_asset(&c, &before, "v3.7.0", exe, 100, Some(&old));
        seed_uploaded_asset(&c, &day, "v3.7.0", exe, 105, Some(&old));
        for (name, n) in [
            ("AnkiMiner-3.8.0-Linux-x86_64.AppImage", 2),
            ("AnkiMiner-3.8.0-Linux-x86_64.AppImage.zsync", 0),
            ("AnkiMiner-3.8.0-Windows-x86_64-Setup.exe", 7),
            ("AnkiMiner-3.8.0-macOS-arm64.dmg", 2),
            ("AnkiMiner-3.8.0-macOS-x86_64.dmg", 0),
            ("anki-miner_3.8.0_amd64.deb", 0),
        ] {
            seed_uploaded_asset(&c, &day, "v3.8.0", name, n, Some(&new));
        }

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(deltas_on(&rows, &day), vec![(ChangeMetric::Downloads, 16)]);
    }

    #[test]
    fn an_asset_uploaded_after_its_days_last_reading_counts_in_full_the_next_day() {
        // Uploaded at 23:30, after the day's last hourly reading: first read
        // the next day, still holding nothing but new downloads.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let old = at(&days_ago(30), "10:00");
        let late = at(&days_ago(2), "23:30");
        seed_uploaded_asset(&c, &days_ago(3), "v1", "a.bin", 10, Some(&old));
        seed_uploaded_asset(&c, &days_ago(2), "v1", "a.bin", 12, Some(&old));
        seed_uploaded_asset(&c, &days_ago(1), "v1", "a.bin", 13, Some(&old));
        seed_uploaded_asset(&c, &days_ago(1), "v2", "b.bin", 4, Some(&late));

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(
            deltas_on(&rows, &days_ago(1)),
            vec![(ChangeMetric::Downloads, 5)]
        );
    }

    #[test]
    fn an_asset_uploaded_while_watchpost_was_not_reading_counts_in_full_on_its_first_reading() {
        // Down from -5 to -2, and b.bin went up at -4: the first reading
        // after the gap carries a.bin's 5 since -6, and so b.bin's 20.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let old = at(&days_ago(30), "10:00");
        seed_uploaded_asset(&c, &days_ago(6), "v1", "a.bin", 10, Some(&old));
        seed_uploaded_asset(&c, &days_ago(1), "v1", "a.bin", 15, Some(&old));
        let gap = at(&days_ago(4), "10:00");
        seed_uploaded_asset(&c, &days_ago(1), "v2", "b.bin", 20, Some(&gap));

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(
            deltas_on(&rows, &days_ago(1)),
            vec![(ChangeMetric::Downloads, 25)]
        );
    }

    #[test]
    fn assets_uploaded_in_the_same_second_each_count_in_full() {
        // One CI upload gives a release's assets one shared time.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let old = at(&days_ago(30), "10:00");
        let up = at(&days_ago(1), "08:54");
        seed_uploaded_asset(&c, &days_ago(2), "v1", "a.bin", 10, Some(&old));
        seed_uploaded_asset(&c, &days_ago(1), "v2", "linux", 4, Some(&up));
        seed_uploaded_asset(&c, &days_ago(1), "v2", "mac", 3, Some(&up));

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(
            deltas_on(&rows, &days_ago(1)),
            vec![(ChangeMetric::Downloads, 7)]
        );
    }

    #[test]
    fn history_stamped_before_its_upload_day_is_never_counted_as_new() {
        // Before upload times were recorded, app.bin was deleted and uploaded
        // again at -2, and that day's row kept the old asset's higher count.
        // The first sync after the upgrade stamps the new asset's time onto
        // every earlier app.bin row; the rows dated before -2 must stay on
        // their old arithmetic rather than count the old asset's 400 as new.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        seed_release_asset(&c, &days_ago(6), "v0", "other.bin", 9);
        seed_release_asset(&c, &days_ago(4), "v1", "app.bin", 400);
        seed_release_asset(&c, &days_ago(3), "v1", "app.bin", 495);
        seed_release_asset(&c, &days_ago(2), "v1", "app.bin", 500);
        let new = at(&days_ago(2), "10:00");
        seed_uploaded_asset(&c, &days_ago(1), "v1", "app.bin", 5, Some(&new));

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert!(deltas_on(&rows, &days_ago(4)).is_empty(), "{rows:?}");
        assert_eq!(
            deltas_on(&rows, &days_ago(3)),
            vec![(ChangeMetric::Downloads, 95)]
        );
        assert_eq!(
            deltas_on(&rows, &days_ago(2)),
            vec![(ChangeMetric::Downloads, 5)]
        );
        assert!(deltas_on(&rows, &days_ago(1)).is_empty(), "{rows:?}");
    }

    #[test]
    fn an_asset_uploaded_before_the_first_reading_enters_the_feed_on_its_second() {
        // An asset already up for a month when first read has no predecessor,
        // so its whole backlog is a reading rather than a day's downloads. It
        // starts contributing once there are two observations to subtract.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let first = days_ago(2);
        let second = days_ago(1);
        let old = at(&days_ago(30), "10:00");
        let asset = |n: i64| {
            vec![AssetSnapshot {
                release_tag: "v1".into(),
                asset_name: "linux".into(),
                download_count: n,
                created_at: Some(old.clone()),
            }]
        };
        upsert_release_assets(&c, 1, &first, &asset(500)).unwrap();
        upsert_release_assets(&c, 1, &second, &asset(507)).unwrap();

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert!(deltas_on(&rows, &first).is_empty(), "{rows:?}");
        assert_eq!(
            deltas_on(&rows, &second),
            vec![(ChangeMetric::Downloads, 7)]
        );
    }

    #[test]
    fn a_download_count_that_falls_adds_nothing_rather_than_cancelling_a_gain() {
        // GitHub's counter never falls, so "mac" down 5 is an asset deleted
        // and uploaded again under the same name. Nobody un-downloaded
        // anything: the day gained linux's 5, and the fall must not erase it.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let before = days_ago(2);
        let after = days_ago(1);
        for (date, linux, mac) in [(&before, 10, 20), (&after, 15, 15)] {
            for (name, n) in [("linux", linux), ("mac", mac)] {
                seed_release_asset(&c, date, "v1", name, n);
            }
        }

        let rows = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(deltas_on(&rows, &after), vec![(ChangeMetric::Downloads, 5)]);
    }

    #[test]
    fn a_day_whose_assets_gained_nothing_is_not_a_change() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        for date in [days_ago(2), days_ago(1)] {
            seed_release_asset(&c, &date, "v1", "linux", 10);
            seed_release_asset(&c, &date, "v1", "mac", 20);
        }

        assert!(recent_changes(&c, 7, 20).unwrap().is_empty());
    }

    #[test]
    fn the_feed_and_the_growth_badges_count_the_same_downloads() {
        // One arithmetic, two surfaces: every day's feed delta is the gain the
        // badges add up, whatever the assets did that day — grew, fell after a
        // re-upload, left, or first appeared.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        let rows = [
            (6, "v1", "a.bin", 10),
            (5, "v1", "a.bin", 14),
            (4, "v1", "a.bin", 3),
            (4, "v2", "b.bin", 7),
            (3, "v1", "a.bin", 9),
            (3, "v2", "b.bin", 12),
            (2, "v2", "b.bin", 20),
            (1, "v2", "b.bin", 21),
            (1, "v3", "c.bin", 4),
        ];
        for (ago, tag, name, n) in rows {
            seed_release_asset(&c, &days_ago(ago), tag, name, n);
        }

        let feed = recent_changes(&c, 7, 20).unwrap();
        let gained = dense_downloads_gained(&c, 1, 7).unwrap();
        for (date, gain) in &gained {
            let delta = deltas_on(&feed, date)
                .iter()
                .find(|(m, _)| *m == ChangeMetric::Downloads)
                .map_or(0, |(_, d)| *d);
            assert_eq!(delta, gain.unwrap_or(0), "on {date}: feed {feed:?}");
        }
        // And the arithmetic is not vacuous. -4 is a fall plus a baseline.
        assert_eq!(
            values(&gained),
            [0, 4, 0, 11, 8, 1]
                .map(Some)
                .into_iter()
                .chain([None])
                .collect::<Vec<_>>()
        );
    }

    /// The feed reads only from the last reading before its window. An asset
    /// absent from that one reading and back inside the window still gained
    /// since the reading it was last in, as the badges say.
    #[test]
    fn an_asset_missing_from_the_reading_before_the_window_still_gains_when_it_returns() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        seed_release_asset(&c, &days_ago(6), "v1", "a.bin", 10);
        seed_release_asset(&c, &days_ago(6), "v1", "b.bin", 100);
        seed_release_asset(&c, &days_ago(4), "v1", "b.bin", 101);
        seed_release_asset(&c, &days_ago(1), "v1", "a.bin", 15);
        seed_release_asset(&c, &days_ago(1), "v1", "b.bin", 103);

        let feed = recent_changes(&c, 3, 20).unwrap();
        assert_eq!(
            deltas_on(&feed, &days_ago(1)),
            [(ChangeMetric::Downloads, 7)]
        );
        let gained = dense_downloads_gained(&c, 1, 3).unwrap();
        assert_eq!(values(&gained), vec![None, Some(7), None]);
    }

    #[test]
    fn untracked_and_hidden_repos_never_appear() {
        let c = test_conn();
        seed_repo(&c, 1); // tracked = 0
        seed_tracked_repo(&c, 2);
        mark_hidden(&c, &[2]).unwrap();
        for id in [1, 2] {
            upsert_stats(&c, id, &days_ago(2), &snap!(stars: Some(40))).unwrap();
            upsert_stats(&c, id, &days_ago(1), &snap!(stars: Some(43))).unwrap();
        }

        assert!(recent_changes(&c, 7, 20).unwrap().is_empty());
    }

    #[test]
    fn rows_are_newest_first_and_bounded_by_the_limit() {
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        // Stars climbing by one a day for five days: four changes.
        for (offset, stars) in (1..=5).rev().zip(40..) {
            upsert_stats(&c, 1, &days_ago(offset), &snap!(stars: Some(stars))).unwrap();
        }

        let all = recent_changes(&c, 7, 20).unwrap();
        assert_eq!(all.len(), 4, "{all:?}");
        let dates: Vec<&str> = all.iter().map(|r| r.date.as_str()).collect();
        let mut sorted = dates.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(dates, sorted, "newest first");

        let capped = recent_changes(&c, 7, 2).unwrap();
        assert_eq!(capped.len(), 2);
        assert_eq!(capped[0].date, all[0].date, "the limit keeps the newest");
    }

    #[test]
    fn a_zero_day_window_is_empty() {
        // Matches `dense_series`: 0 is an empty range, never an "all time"
        // sentinel.
        let c = test_conn();
        seed_tracked_repo(&c, 1);
        upsert_stats(&c, 1, &days_ago(2), &snap!(stars: Some(40))).unwrap();
        upsert_stats(&c, 1, &days_ago(1), &snap!(stars: Some(43))).unwrap();

        assert!(recent_changes(&c, 0, 20).unwrap().is_empty());
    }
}
