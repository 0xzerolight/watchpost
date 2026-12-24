//! All-time referrers and paths, rebuilt from GitHub's rolling 14-day counts.

use rusqlite::{Connection, params};

use crate::errors::DbError;
use crate::types::{PopularItem, PopularKind};

/// How many rows [`popular_items`] returns at most. All-time aggregation
/// never forgets a key, so without a cap the tables would list every
/// referrer/path ever seen and only grow.
const POPULAR_LIMIT: usize = 20;

/// How many days apart two rolling 14-day counts must be to share no traffic.
///
/// One more than the window's 14: a stored row is the day's maximum, so a row
/// read just after midnight can still hold the previous day's window.
const DISJOINT_COUNT_DAYS: i64 = 15;

/// One referrer's or path's running all-time figures, fed its rows oldest
/// first by [`popular_items`].
#[derive(Default)]
struct PopularFold {
    /// Total views up to each observed day, as `(day number, total)`,
    /// ascending in both.
    totals: Vec<(i64, i64)>,
    title: Option<String>,
    uniques: i64,
}

impl PopularFold {
    fn add(&mut self, day: i64, title: Option<String>, count: i64, uniques: i64) {
        // The newest total whose window ended before this row's began: what
        // `count` adds to without overlap. `partition_point` is the number of
        // such rows, the vector being in date order.
        let disjoint = self
            .totals
            .partition_point(|(d, _)| *d <= day - DISJOINT_COUNT_DAYS);
        let before = disjoint.checked_sub(1).map_or(0, |i| self.totals[i].1);
        let total = self.total().max(before + count);
        self.totals.push((day, total));
        self.title = title.or(self.title.take());
        self.uniques = self.uniques.max(uniques);
    }

    fn total(&self) -> i64 {
        self.totals.last().map_or(0, |(_, total)| *total)
    }
}

/// The busiest referrers or paths over everything stored, busiest first and
/// capped at [`POPULAR_LIMIT`] rows.
///
/// GitHub reports each key's views as a rolling 14-day total, so the all-time
/// figure has to be rebuilt from overlapping windows. A row's total is the
/// larger of two things known to have happened: the total as of the row
/// before it, and the row's own count on top of the total as of the newest row
/// far enough back to share no day with it ([`DISJOINT_COUNT_DAYS`]). Neither
/// counts a view twice, so the figure never exceeds the real traffic. It can
/// fall short: before watchpost was installed, across downtime, and while a
/// key was too quiet for GitHub's top ten.
///
/// Rejected: summing the day-over-day increases, `SUM(MAX(count_delta, 0))`.
/// The views expiring from the window hide as many new ones, so a source
/// sending a steady ten a day stopped at 140 for good and one old spike
/// outranked it. A plain `SUM(count_delta)` is worse, telescoping to the last
/// count read, and `SUM(count)` counts each view once per day it stayed in the
/// window.
///
/// Folded here rather than in SQL because each total depends on an earlier
/// one. GitHub lists ten keys at a time, so the rows are few.
///
/// Uniques are the peak count, never a sum: the same person may be behind two
/// readings. The title is the newest one read, since a page can be renamed.
pub fn popular_items(
    conn: &Connection,
    repo_id: i64,
    kind: PopularKind,
) -> Result<Vec<PopularItem>, DbError> {
    // Referrers have no title column, so that table selects a literal NULL:
    // the two kinds keep one row type and one fold.
    let (table, key, title) = match kind {
        PopularKind::Referrers => ("repo_referrers", "referrer", "NULL"),
        PopularKind::Paths => ("repo_popular_paths", "path", "title"),
    };
    // The day as an integer. The cast drops the half every midnight's Julian
    // day carries, so differences are whole days.
    let mut stmt = conn.prepare(&format!(
        "SELECT {key}, CAST(julianday(date) AS INTEGER), {title}, count, uniques
         FROM {table}
         WHERE repo_id = ?1
         ORDER BY date"
    ))?;
    let mut rows = stmt.query(params![repo_id])?;
    let mut folds: std::collections::HashMap<String, PopularFold> =
        std::collections::HashMap::new();
    while let Some(row) = rows.next()? {
        folds.entry(row.get(0)?).or_default().add(
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        );
    }

    let mut items: Vec<PopularItem> = folds
        .into_iter()
        .map(|(name, fold)| PopularItem {
            name,
            count: fold.total(),
            title: fold.title,
            uniques: fold.uniques,
        })
        .collect();
    // The name breaks ties, or the map's order would decide which equal keys
    // make the cut, differently on each load.
    items.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    items.truncate(POPULAR_LIMIT);
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{days_ago, seed_referrer, seed_repo, test_conn};
    use crate::db::queries::upsert_paths;
    use crate::types::PopularDay;

    fn top_referrers(conn: &Connection) -> Vec<(String, i64)> {
        popular_items(conn, 1, PopularKind::Referrers)
            .unwrap()
            .into_iter()
            .map(|item| (item.name, item.count))
            .collect()
    }

    #[test]
    fn popular_uniques_is_peak_not_sum() {
        // referrer uniques 5 on day1, 3 on day2 -> popular_items reports 5
        // (MAX), never 8 (sum) or delta-sum.
        let c = test_conn();
        seed_repo(&c, 1);
        seed_referrer(&c, &days_ago(2), "google", 5, 5);
        seed_referrer(&c, &days_ago(1), "google", 8, 3);
        let items = popular_items(&c, 1, PopularKind::Referrers).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].uniques, 5);
        assert_eq!(items[0].count, 8);
    }

    #[test]
    fn popular_count_accumulates_increases_not_last_snapshot() {
        // Rolling 14-day counts 10, 500, 120, 5 over four days. The last
        // snapshot says 5; 500 views were seen arriving.
        let c = test_conn();
        seed_repo(&c, 1);
        for (n, count) in [(4, 10), (3, 500), (2, 120), (1, 5)] {
            seed_referrer(&c, &days_ago(n), "hn", count, 1);
        }
        assert_eq!(top_referrers(&c), [("hn".to_owned(), 500)]);
    }

    /// Ten views a day for sixty days. The rolling count climbs to 140 and
    /// then never moves, because each day's new views replace the ones that
    /// expire; the all-time figure has to keep climbing regardless.
    #[test]
    fn a_steady_referrer_keeps_adding_up_after_its_rolling_count_levels_off() {
        let c = test_conn();
        seed_repo(&c, 1);
        for day in 0..60 {
            let rolling = 10 * (day + 1).min(14);
            seed_referrer(&c, &days_ago(59 - day), "steady", rolling, 1);
        }
        // One spike that is larger than any rolling count above.
        seed_referrer(&c, &days_ago(30), "spike", 500, 1);

        let top = top_referrers(&c);
        assert_eq!(top[0].0, "steady", "{top:?}");
        // Never above the 600 real views, and short only by the day the
        // 15-day step leaves between one window and the next.
        assert_eq!(top, [("steady".into(), 560), ("spike".into(), 500)]);
    }

    /// Days nobody read, or on which the key fell out of GitHub's top ten,
    /// lose the views only they could have shown and never invent any.
    #[test]
    fn missed_days_leave_an_all_time_count_short_but_never_too_high() {
        let c = test_conn();
        seed_repo(&c, 1);
        // Windows 14 days apart can share a day, so the second only replaces
        // the first; 15 apart they cannot, so they add up.
        seed_referrer(&c, &days_ago(40), "overlapping", 100, 1);
        seed_referrer(&c, &days_ago(26), "overlapping", 90, 1);
        seed_referrer(&c, &days_ago(40), "disjoint", 100, 1);
        seed_referrer(&c, &days_ago(25), "disjoint", 90, 1);
        // Ten a day from forty days ago, read only every tenth day.
        for (n, rolling) in [(31, 100), (21, 140), (11, 140), (1, 140)] {
            seed_referrer(&c, &days_ago(n), "sparse", rolling, 1);
        }
        assert_eq!(
            top_referrers(&c),
            [
                ("sparse".into(), 280), // two whole windows, of 400 real views
                ("disjoint".into(), 190),
                ("overlapping".into(), 100),
            ]
        );
    }

    #[test]
    fn popular_dead_key_keeps_its_first_count_and_stops_there() {
        // A referrer seen once, 200 days ago, stays listed at exactly the
        // count it had, so a live key that adds up past it outranks it.
        let c = test_conn();
        seed_repo(&c, 1);
        seed_referrer(&c, &days_ago(200), "dead.example", 40, 4);
        for n in [16, 1] {
            seed_referrer(&c, &days_ago(n), "live.example", 30, 3);
        }
        assert_eq!(
            top_referrers(&c),
            [("live.example".into(), 60), ("dead.example".into(), 40)]
        );
    }

    #[test]
    fn a_path_shows_its_newest_title_not_its_alphabetically_last_one() {
        let c = test_conn();
        seed_repo(&c, 1);
        for (n, title) in [(3, Some("Zeta old")), (2, Some("Alpha new")), (1, None)] {
            let row = PopularDay {
                name: "/docs".into(),
                title: title.map(str::to_owned),
                count: 5,
                uniques: 1,
            };
            upsert_paths(&c, 1, &days_ago(n), &[row]).unwrap();
        }
        let items = popular_items(&c, 1, PopularKind::Paths).unwrap();
        // The newest row carries no title, which is "not read", not "none".
        assert_eq!(items[0].title.as_deref(), Some("Alpha new"));
    }

    #[test]
    fn popular_items_caps_the_row_count_and_orders_ties_by_name() {
        // Counts 1..=25 plus a second 25: 20 rows back, and they are the 20
        // busiest (counts 7..=25), not an arbitrary twenty.
        let c = test_conn();
        seed_repo(&c, 1);
        let date = days_ago(1);
        for i in 1..=25 {
            seed_referrer(&c, &date, &format!("ref{i}.example"), i, 1);
        }
        seed_referrer(&c, &date, "also25.example", 25, 1);
        let top = top_referrers(&c);
        assert_eq!(top.len(), 20);
        assert_eq!(top[0], ("also25.example".into(), 25));
        assert_eq!(top[1], ("ref25.example".into(), 25));
        assert!(top.iter().all(|(_, count)| *count >= 7), "{top:?}");
    }
}
