//! Query functions on top of `Db::call`'s `&Connection`.
//!
//! Names carry the family: writers lead with a verb (`upsert_*`, `record_*`,
//! `mark_*`), dense per-day readers are `dense_*`, export readers `export_*`.

use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::errors::DbError;
use crate::types::{
    AssetSnapshot, ChangeMetric, ContainerPullRow, Event, EventSource, GhRepo, Metric, NewEvent,
    PopularDay, PopularItem, PopularKind, PopularRow, Release, ReleaseAssetRow, RepoChange,
    RepoOverview, RepoRow, StatRow, StatSnapshot, TrafficDay, TrafficKind,
};

// A new settings key is one more const here and no migration: v3 made the
// `settings` table generic so a further runtime setting costs nothing, and a
// database-only key such as `landing_page` needs nothing else. A key that also
// reads a `WATCHPOST_*` variable needs a `Config` field, its `from_env` parse, a
// `redacted_summary` line, a `resolve_*` precedence fn, an `.env.example` entry
// and a doctor line. `Config` has no `Default`, so every test that writes a
// `Config { … }` literal (tests/ and three unit-test modules) needs it too.

/// Settings key holding the GitHub PAT the setup page saved.
pub const GITHUB_TOKEN_KEY: &str = "github_token";

/// Settings key holding the sync interval the settings page saved.
pub const SYNC_INTERVAL_KEY: &str = "sync_interval";

/// Settings key holding the page the root opens on.
pub const LANDING_PAGE_KEY: &str = "landing_page";

/// Settings key holding the repo page charts that are switched off.
pub const HIDDEN_CHARTS_KEY: &str = "hidden_charts";

/// Read one setting. `None` means the key was never written — not an error.
pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>, DbError> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(DbError::from)
}

/// Write one setting, replacing any previous value for that key.
pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (key, value),
    )?;
    Ok(())
}

/// Remove one setting. A key that was never written is not an error — the
/// outcome is the same either way, and the caller wants the state, not the
/// history.
pub fn delete_setting(conn: &Connection, key: &str) -> Result<(), DbError> {
    conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    Ok(())
}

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

// ---------------------------------------------------------------------------
// Upserts
// ---------------------------------------------------------------------------

/// Insert or refresh one repo's metadata. Rediscovery also clears `hidden`,
/// which keeps the invariant "hidden ⇔ absent from the last successful
/// discovery": a repo hidden by a truncated upstream listing comes back on the
/// next listing that includes it, instead of being invisible forever with no
/// recovery path but a sqlite shell.
///
/// The id is the repo; the name is only where GitHub serves it, and a name
/// can pass to another id: rename a repo and create a new one under the old
/// name, and the listing hands that name to the newcomer while the renamed
/// repo's row still holds it. That row is the stale one, so it is parked under
/// a name no GitHub repo can have (they never contain a space) rather than
/// failing the whole listing on `UNIQUE(name)`. When the renamed repo is listed
/// too, its own upsert writes its new name in the same transaction.
pub fn upsert_repo(conn: &Connection, repo: &GhRepo) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET name = name || ' (id ' || id || ')' WHERE name = ?1 AND id <> ?2",
        params![repo.full_name, repo.id],
    )?;
    conn.execute(
        "INSERT INTO repos (id, name, description, homepage, archived, fork)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name,
           description = excluded.description,
           homepage = excluded.homepage,
           archived = excluded.archived,
           fork = excluded.fork,
           hidden = 0",
        params![
            repo.id,
            repo.full_name,
            repo.description,
            repo.homepage,
            repo.archived,
            repo.fork
        ],
    )?;
    Ok(())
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
fn update_deltas_table(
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

// ---------------------------------------------------------------------------
// Repo lifecycle
// ---------------------------------------------------------------------------

fn map_repo_row(row: &rusqlite::Row) -> rusqlite::Result<RepoRow> {
    Ok(RepoRow {
        id: row.get("id")?,
        name: row.get("name")?,
        description: row.get("description")?,
        homepage: row.get("homepage")?,
        archived: row.get("archived")?,
        fork: row.get("fork")?,
        tracked: row.get("tracked")?,
        hidden: row.get("hidden")?,
        stars_synced: row.get("stars_synced")?,
        last_synced_at: row.get("last_synced_at")?,
        last_error: row.get("last_error")?,
        error_streak: row.get("error_streak")?,
        backoff_until: row.get("backoff_until")?,
    })
}

const REPO_COLS: &str = "id, name, description, homepage, archived, fork, tracked, hidden,
     stars_synced, last_synced_at, last_error, error_streak, backoff_until";

pub fn tracked_repos(conn: &Connection) -> Result<Vec<RepoRow>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REPO_COLS} FROM repos WHERE tracked = 1 AND hidden = 0 ORDER BY name"
    ))?;
    let rows = stmt
        .query_map([], map_repo_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every repo discovery has ever seen and not hidden, tracked or not — what
/// the settings picker offers. `tracked_repos` is the collector's view; this
/// one is the user's, so it is in the order a person would look a name up in:
/// SQLite's default puts every capital before every lower-case letter.
pub fn known_repos(conn: &Connection) -> Result<Vec<RepoRow>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REPO_COLS} FROM repos WHERE hidden = 0 ORDER BY name COLLATE NOCASE, name"
    ))?;
    let rows = stmt
        .query_map([], map_repo_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn set_tracked(conn: &Connection, repo_id: i64, tracked: bool) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET tracked = ?2 WHERE id = ?1",
        params![repo_id, tracked],
    )?;
    Ok(())
}

/// Hide repos no longer present upstream (e.g. renamed/deleted/transferred).
/// Parameterized — never string-joins ids into the `IN (...)` list.
pub fn mark_hidden(conn: &Connection, missing_ids: &[i64]) -> Result<(), DbError> {
    if missing_ids.is_empty() {
        return Ok(());
    }
    let placeholders = missing_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("UPDATE repos SET hidden = 1 WHERE id IN ({placeholders})");
    conn.execute(&sql, params_from_iter(missing_ids.iter()))?;
    Ok(())
}

pub fn record_sync_ok(conn: &Connection, repo_id: i64, at: &str) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET last_synced_at = ?2, last_error = NULL, error_streak = 0, backoff_until = NULL
         WHERE id = ?1",
        params![repo_id, at],
    )?;
    Ok(())
}

/// A sync that wrote something but not everything: the repo answered, so it
/// counts as synced and is taken out of backoff, while `last_error` keeps the
/// endpoints that failed.
///
/// `error_streak` is deliberately left alone. It is the exponent behind
/// [`record_sync_err`]'s backoff, and data landing means the repo is healthy
/// enough to try again next cycle — counting partials would walk the streak up
/// until the first total failure backed off for a day instead of 30 minutes.
pub fn record_sync_partial(
    conn: &Connection,
    repo_id: i64,
    at: &str,
    err: &str,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET last_synced_at = ?2, last_error = ?3, backoff_until = NULL
         WHERE id = ?1",
        params![repo_id, at, err],
    )?;
    Ok(())
}

pub fn record_sync_err(
    conn: &Connection,
    repo_id: i64,
    err: &str,
    backoff_until: Option<&str>,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET last_error = ?2, error_streak = error_streak + 1, backoff_until = ?3
         WHERE id = ?1",
        params![repo_id, err, backoff_until],
    )?;
    Ok(())
}

/// Note on a repo why it was not synced when the failure was the cycle's and
/// not its own: a rejected token, or GitHub out of reach.
///
/// Only `last_error` changes, so the dashboard still says the repo is behind.
/// [`record_sync_err`]'s streak and backoff are deliberately left out: they
/// would keep every repo waiting for hours after the token or the network was
/// back, for a failure none of them caused.
pub fn record_sync_aborted(conn: &Connection, repo_id: i64, err: &str) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET last_error = ?2 WHERE id = ?1",
        params![repo_id, err],
    )?;
    Ok(())
}

/// Take every repo out of backoff, for a new token: whatever the old one was
/// refused for may work now, and a repo left waiting would sit out up to a day.
/// `last_error` stays until a sync replaces it, because it is still the last
/// thing known about the repo.
pub fn clear_backoff(conn: &Connection) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET error_streak = 0, backoff_until = NULL",
        [],
    )?;
    Ok(())
}

pub fn mark_stars_synced(conn: &Connection, repo_id: i64) -> Result<(), DbError> {
    conn.execute(
        "UPDATE repos SET stars_synced = 1 WHERE id = ?1",
        params![repo_id],
    )?;
    Ok(())
}

pub fn repos_needing_star_backfill(conn: &Connection) -> Result<Vec<RepoRow>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REPO_COLS} FROM repos
         WHERE tracked = 1 AND hidden = 0 AND stars_synced = 0 ORDER BY name"
    ))?;
    let rows = stmt
        .query_map([], map_repo_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Reads: overview, series, asset series, popular items
// ---------------------------------------------------------------------------

fn map_overview_row(r: &rusqlite::Row) -> rusqlite::Result<RepoOverview> {
    Ok(RepoOverview {
        repo_id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        homepage: r.get(3)?,
        archived: r.get(4)?,
        fork: r.get(5)?,
        last_synced_at: r.get(6)?,
        last_error: r.get(7)?,
        error_streak: r.get(8)?,
        date: r.get(9)?,
        stars: r.get(10)?,
        forks: r.get(11)?,
        watchers: r.get(12)?,
        issues: r.get(13)?,
        prs: r.get(14)?,
        event_count: r.get(15)?,
    })
}

/// The overview projection, either for every visible repo or for one.
///
/// Both callers share this one statement so the column order can never drift
/// away from [`map_overview_row`]'s positional reads. `one_repo` splices the
/// `?1` filter into the events CTE as well as the outer `WHERE`, so a page for
/// one repo does not count every other repo's events first. The literal
/// fragments are built here, never from caller input.
///
/// Each level is its own column's newest observed value, not the newest row's.
/// The endpoints fail independently and the traffic upsert writes rows holding
/// only its own columns, so the newest row can lack a star count that was read
/// yesterday. Levels carry forward ([`Metric::carries_forward`]); taking the
/// whole newest row printed that star count as never observed beside a chart
/// still drawing it. Every lookup is one seek on the `(repo_id, date)` primary
/// key.
fn overview_sql(one_repo: bool) -> String {
    let (scope, outer, order) = if one_repo {
        ("WHERE repo_id = ?1", "AND r.id = ?1", "")
    } else {
        ("", "", "ORDER BY r.name COLLATE NOCASE, r.name")
    };
    let levels = [
        Metric::Stars,
        Metric::Forks,
        Metric::Watchers,
        Metric::Issues,
        Metric::Prs,
    ]
    .map(|metric| {
        let col = metric.column();
        format!(
            "(SELECT s.{col} FROM repo_stats s
                 WHERE s.repo_id = r.id AND s.{col} IS NOT NULL
                 ORDER BY s.date DESC LIMIT 1)"
        )
    })
    .join(",\n                ");
    format!(
        "WITH ev AS (
             SELECT repo_id, COUNT(*) AS event_count FROM events {scope} GROUP BY repo_id
         )
         SELECT r.id, r.name, r.description, r.homepage, r.archived, r.fork,
                r.last_synced_at, r.last_error, r.error_streak,
                (SELECT MAX(s.date) FROM repo_stats s WHERE s.repo_id = r.id),
                {levels},
                COALESCE(ev.event_count, 0) AS event_count
         FROM repos r
         LEFT JOIN ev ON ev.repo_id = r.id
         WHERE r.tracked = 1 AND r.hidden = 0 {outer}
         {order}"
    )
}

/// Dashboard projection: one row per tracked, visible repo, with its last
/// known levels, the day of its newest `repo_stats` row and its total event
/// count.
pub fn repo_overview(conn: &Connection) -> Result<Vec<RepoOverview>, DbError> {
    let mut stmt = conn.prepare(&overview_sql(false))?;
    let rows = stmt
        .query_map([], map_overview_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The same projection for a single repo, for the page that renders one.
///
/// `None` means the repo has no page — untracked, hidden upstream, or never
/// discovered at all — which is exactly [`repo_overview`]'s predicate, so a
/// repo the dashboard does not link to 404s.
pub fn repo_overview_one(conn: &Connection, repo_id: i64) -> Result<Option<RepoOverview>, DbError> {
    let row = conn
        .query_row(&overview_sql(true), params![repo_id], map_overview_row)
        .optional()?;
    Ok(row)
}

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
fn asset_gains_cte(rows: &'static str) -> String {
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

// ---------------------------------------------------------------------------
// Events CRUD
// ---------------------------------------------------------------------------

fn map_event_row(row: &rusqlite::Row) -> rusqlite::Result<Event> {
    Ok(Event {
        id: row.get("id")?,
        repo_id: row.get("repo_id")?,
        date: row.get("date")?,
        title: row.get("title")?,
        notes: row.get("notes")?,
        url: row.get("url")?,
        kind: row.get("kind")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        source: EventSource::Owner,
    })
}

pub fn insert_event(conn: &Connection, e: &NewEvent) -> Result<i64, DbError> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO events (repo_id, date, title, notes, url, kind, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![e.repo_id, e.date, e.title, e.notes, e.url, e.kind, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// One event, scoped to the repo that owns it. `None` covers both "no such
/// event" and "that event belongs to another repo", which is what a handler
/// holding two path segments needs before it touches anything.
pub fn event_by_id(conn: &Connection, repo_id: i64, id: i64) -> Result<Option<Event>, DbError> {
    let mut stmt = conn.prepare("SELECT * FROM events WHERE id = ?1 AND repo_id = ?2")?;
    let row = stmt
        .query_map(params![id, repo_id], map_event_row)?
        .next()
        .transpose()?;
    Ok(row)
}

/// Whether `repo_id` names a repo watchpost has a page for.
///
/// Same predicate as [`repo_overview`], so an event route 404s exactly where
/// the repo page does — an untracked or upstream-hidden repo has neither.
pub fn repo_is_visible(conn: &Connection, repo_id: i64) -> Result<bool, DbError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM repos WHERE id = ?1 AND tracked = 1 AND hidden = 0",
        params![repo_id],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

/// Not scoped by repo: a caller holding an id that came from a URL must prove
/// ownership first with [`event_by_id`].
pub fn update_event(conn: &Connection, id: i64, e: &NewEvent) -> Result<(), DbError> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE events SET date = ?2, title = ?3, notes = ?4, url = ?5, kind = ?6, updated_at = ?7
         WHERE id = ?1",
        params![id, e.date, e.title, e.notes, e.url, e.kind, now],
    )?;
    Ok(())
}

/// Not scoped by repo — see [`update_event`].
pub fn delete_event(conn: &Connection, id: i64) -> Result<(), DbError> {
    conn.execute("DELETE FROM events WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn events_for_repo(
    conn: &Connection,
    repo_id: i64,
    kind: Option<&str>,
) -> Result<Vec<Event>, DbError> {
    let rows = match kind {
        Some(k) => {
            let mut stmt = conn.prepare(
                "SELECT * FROM events WHERE repo_id = ?1 AND kind = ?2 ORDER BY date DESC, id DESC",
            )?;
            stmt.query_map(params![repo_id, k], map_event_row)?
                .collect::<Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = conn
                .prepare("SELECT * FROM events WHERE repo_id = ?1 ORDER BY date DESC, id DESC")?;
            stmt.query_map(params![repo_id], map_event_row)?
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    Ok(rows)
}

/// Make `releases` the repo's whole list, as one `/releases` read returned it.
///
/// Replaced rather than merged, so a release deleted or turned back into a
/// draft on GitHub leaves with the next sync. `OR REPLACE` because a release
/// published while the pages are being read can appear on two of them.
pub fn replace_releases(
    conn: &Connection,
    repo_id: i64,
    releases: &[Release],
) -> Result<(), DbError> {
    conn.execute("DELETE FROM releases WHERE repo_id = ?1", params![repo_id])?;
    let mut stmt = conn.prepare(
        "INSERT OR REPLACE INTO releases (repo_id, id, date, tag, name, url, prerelease)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for r in releases {
        stmt.execute(params![
            repo_id,
            r.id,
            r.date,
            r.tag,
            r.name,
            r.url,
            r.prerelease
        ])?;
    }
    Ok(())
}

/// A repo's published releases, newest first.
fn releases_for_repo(conn: &Connection, repo_id: i64) -> Result<Vec<Release>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, date, tag, name, url, prerelease FROM releases
         WHERE repo_id = ?1 ORDER BY date DESC, id DESC",
    )?;
    let rows = stmt
        .query_map(params![repo_id], |r| {
            Ok(Release {
                id: r.get(0)?,
                date: r.get(1)?,
                tag: r.get(2)?,
                name: r.get(3)?,
                url: r.get(4)?,
                prerelease: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// What the repo page's events list and chart markers show: the user's events
/// and the repo's GitHub releases, newest first. [`events_for_repo`] is the
/// user's own rows alone, which is what the export ships.
pub fn timeline(conn: &Connection, repo_id: i64) -> Result<Vec<Event>, DbError> {
    Ok(crate::timeline::merge(
        repo_id,
        events_for_repo(conn, repo_id, None)?,
        &releases_for_repo(conn, repo_id)?,
    ))
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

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

/// `PRAGMA user_version` — which migration the file is at. Stamped into the
/// JSON export so a later reader can tell which shape it is holding.
pub fn schema_version(conn: &Connection) -> Result<i64, DbError> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Every observed `repo_stats` row, oldest first.
///
/// Raw: no carry-forward and no dense calendar, unlike [`dense_series`]. An
/// unobserved column stays `NULL` and an unobserved day has no row at all,
/// which is what the storage actually holds — filling either in is a render
/// decision, and the JSON export is deliberately not a render.
pub fn export_stats(conn: &Connection, repo_id: i64) -> Result<Vec<StatRow>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT date, stars, forks, watchers, issues, prs,
                views_count, views_uniques, clones_count, clones_uniques
         FROM repo_stats WHERE repo_id = ?1 ORDER BY date",
    )?;
    let rows = stmt
        .query_map(params![repo_id], |r| {
            Ok(StatRow {
                date: r.get(0)?,
                stars: r.get(1)?,
                forks: r.get(2)?,
                watchers: r.get(3)?,
                issues: r.get(4)?,
                prs: r.get(5)?,
                views_count: r.get(6)?,
                views_uniques: r.get(7)?,
                clones_count: r.get(8)?,
                clones_uniques: r.get(9)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every observed release-asset reading, oldest first.
pub fn export_release_assets(
    conn: &Connection,
    repo_id: i64,
) -> Result<Vec<ReleaseAssetRow>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT date, release_tag, asset_name, download_count, created_at
         FROM release_assets WHERE repo_id = ?1
         ORDER BY date, release_tag, asset_name",
    )?;
    let rows = stmt
        .query_map(params![repo_id], |r| {
            Ok(ReleaseAssetRow {
                date: r.get(0)?,
                release_tag: r.get(1)?,
                asset_name: r.get(2)?,
                download_count: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every observed GHCR pull reading, oldest first.
pub fn export_container_pulls(
    conn: &Connection,
    repo_id: i64,
) -> Result<Vec<ContainerPullRow>, DbError> {
    let mut stmt = conn
        .prepare("SELECT date, pull_count FROM container_pulls WHERE repo_id = ?1 ORDER BY date")?;
    let rows = stmt
        .query_map(params![repo_id], |r| {
            Ok(ContainerPullRow {
                date: r.get(0)?,
                pull_count: r.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every observed referrer or path row, oldest first, deltas included.
///
/// Unlike [`popular_items`] this aggregates nothing: the daily rows are the
/// record, and the all-time rollup that page shows is one reading of them.
pub fn export_popular(
    conn: &Connection,
    repo_id: i64,
    kind: PopularKind,
) -> Result<Vec<PopularRow>, DbError> {
    // Table and key are chosen here from a two-variant enum, never from input.
    let (table, key, title) = match kind {
        PopularKind::Referrers => ("repo_referrers", "referrer", "NULL"),
        PopularKind::Paths => ("repo_popular_paths", "path", "title"),
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT date, {key}, {title}, count, uniques, count_delta, uniques_delta
         FROM {table} WHERE repo_id = ?1 ORDER BY date, {key}"
    ))?;
    let rows = stmt
        .query_map(params![repo_id], |r| {
            Ok(PopularRow {
                date: r.get(0)?,
                name: r.get(1)?,
                title: r.get(2)?,
                count: r.get(3)?,
                uniques: r.get(4)?,
                count_delta: r.get(5)?,
                uniques_delta: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Analytics
// ---------------------------------------------------------------------------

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

    // ---- substrate-proof test helpers -------------------------------------

    fn test_conn() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        super::super::apply_pragmas(&conn).unwrap();
        super::super::migrations::migrate(&mut conn).unwrap();
        conn
    }

    fn seed_repo(conn: &Connection, id: i64) {
        conn.execute(
            "INSERT INTO repos (id, name) VALUES (?1, ?2)",
            params![id, format!("owner/repo{id}")],
        )
        .unwrap();
    }

    macro_rules! snap {
        ($($field:ident: $val:expr),* $(,)?) => {{
            #[allow(unused_mut)]
            let mut s = StatSnapshot::default();
            $(s.$field = $val;)*
            s
        }};
    }

    fn traffic_days(rows: &[(&str, i64, i64)]) -> Vec<TrafficDay> {
        rows.iter()
            .map(|(d, c, u)| TrafficDay {
                timestamp: format!("{d}T00:00:00Z"),
                count: *c,
                uniques: *u,
            })
            .collect()
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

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

    fn days_ago(n: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(n))
            .format("%Y-%m-%d")
            .to_string()
    }

    // ---- Step 1: substrate proofs ------------------------------------------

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
    fn fk_cascade_on_repo_delete() {
        let c = test_conn();
        seed_repo(&c, 1);
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10))).unwrap();
        insert_event(
            &c,
            &NewEvent {
                repo_id: 1,
                date: "2026-08-01".into(),
                title: "t".into(),
                notes: "".into(),
                url: None,
                kind: None,
            },
        )
        .unwrap();
        assert_eq!(count_rows(&c, "repo_stats"), 1);
        assert_eq!(count_rows(&c, "events"), 1);
        c.execute("DELETE FROM repos WHERE id = 1", []).unwrap();
        assert_eq!(count_rows(&c, "repo_stats"), 0);
        assert_eq!(count_rows(&c, "events"), 0);
    }

    #[test]
    fn event_crud_roundtrip() {
        let c = test_conn();
        seed_repo(&c, 1);
        let id = insert_event(
            &c,
            &NewEvent {
                repo_id: 1,
                date: "2026-08-01".into(),
                title: "launch".into(),
                notes: "n".into(),
                url: None,
                kind: Some("release".into()),
            },
        )
        .unwrap();
        update_event(
            &c,
            id,
            &NewEvent {
                repo_id: 1,
                date: "2026-08-02".into(),
                title: "launch v2".into(),
                notes: "n2".into(),
                url: None,
                kind: Some("release".into()),
            },
        )
        .unwrap();
        let events = events_for_repo(&c, 1, None).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "launch v2");
        assert_eq!(events[0].date, "2026-08-02");
        delete_event(&c, id).unwrap();
        assert!(events_for_repo(&c, 1, None).unwrap().is_empty());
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

    /// One referrer reading: GitHub's rolling 14-day `count` as of `date`.
    fn seed_referrer(conn: &Connection, date: &str, name: &str, count: i64, uniques: i64) {
        let row = PopularDay {
            name: name.into(),
            title: None,
            count,
            uniques,
        };
        upsert_referrers(conn, 1, date, &[row]).unwrap();
    }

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

    // ---- coverage for the rest of the public surface -----------------------

    #[test]
    fn upsert_repo_inserts_and_updates_metadata() {
        let c = test_conn();
        let repo = GhRepo {
            id: 1,
            full_name: "owner/repo".into(),
            description: Some("d".into()),
            homepage: None,
            archived: false,
            fork: false,
            stargazers_count: 5,
            forks_count: 1,
            subscribers_count: Some(2),
            open_issues_count: 0,
        };
        upsert_repo(&c, &repo).unwrap();
        let repo2 = GhRepo {
            description: Some("updated".into()),
            archived: true,
            ..repo
        };
        upsert_repo(&c, &repo2).unwrap();
        let (name, desc, archived): (String, Option<String>, bool) = c
            .query_row(
                "SELECT name, description, archived FROM repos WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "owner/repo");
        assert_eq!(desc, Some("updated".into()));
        assert!(archived);
        assert_eq!(count_rows(&c, "repos"), 1);
    }

    #[test]
    fn upsert_repo_unhides_a_rediscovered_repo() {
        let c = test_conn();
        let repo = GhRepo {
            id: 1,
            full_name: "owner/repo".into(),
            description: None,
            homepage: None,
            archived: false,
            fork: false,
            stargazers_count: 0,
            forks_count: 0,
            subscribers_count: None,
            open_issues_count: 0,
        };
        upsert_repo(&c, &repo).unwrap();
        set_tracked(&c, 1, true).unwrap();
        mark_hidden(&c, &[1]).unwrap();
        assert!(known_repos(&c).unwrap().is_empty());

        // A later listing that includes the repo again must restore it.
        upsert_repo(&c, &repo).unwrap();
        let known = known_repos(&c).unwrap();
        assert_eq!(known.len(), 1);
        assert!(!known[0].hidden);
        // Un-hiding never touches the user's own `tracked` flag.
        assert!(known[0].tracked);
        assert_eq!(tracked_repos(&c).unwrap().len(), 1);
    }

    fn named(id: i64, full_name: &str) -> GhRepo {
        GhRepo {
            id,
            full_name: full_name.into(),
            description: None,
            homepage: None,
            archived: false,
            fork: false,
            stargazers_count: 0,
            forks_count: 0,
            subscribers_count: None,
            open_issues_count: 0,
        }
    }

    fn name_of(conn: &Connection, id: i64) -> String {
        conn.query_row("SELECT name FROM repos WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn upsert_repo_takes_a_name_from_the_row_that_held_it() {
        let c = test_conn();
        upsert_repo(&c, &named(1, "owner/app")).unwrap();

        // Repo 1 was renamed and a new repo 2 took its old name; the listing
        // happens to bring the new repo first.
        upsert_repo(&c, &named(2, "owner/app")).unwrap();
        assert_eq!(name_of(&c, 2), "owner/app");
        assert_eq!(name_of(&c, 1), "owner/app (id 1)");

        upsert_repo(&c, &named(1, "owner/app-old")).unwrap();
        assert_eq!(name_of(&c, 1), "owner/app-old");
        assert_eq!(count_rows(&c, "repos"), 2);
    }

    #[test]
    fn upsert_repo_lets_two_repos_swap_names() {
        let c = test_conn();
        upsert_repo(&c, &named(1, "owner/a")).unwrap();
        upsert_repo(&c, &named(2, "owner/b")).unwrap();

        upsert_repo(&c, &named(1, "owner/b")).unwrap();
        upsert_repo(&c, &named(2, "owner/a")).unwrap();

        assert_eq!(name_of(&c, 1), "owner/b");
        assert_eq!(name_of(&c, 2), "owner/a");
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
    fn tracked_repos_and_set_tracked_and_mark_hidden() {
        let c = test_conn();
        seed_repo(&c, 1);
        seed_repo(&c, 2);
        assert!(tracked_repos(&c).unwrap().is_empty());
        set_tracked(&c, 1, true).unwrap();
        set_tracked(&c, 2, true).unwrap();
        assert_eq!(tracked_repos(&c).unwrap().len(), 2);
        mark_hidden(&c, &[2]).unwrap();
        let tracked = tracked_repos(&c).unwrap();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].id, 1);
        // empty slice must be a no-op, not a malformed `IN ()`
        mark_hidden(&c, &[]).unwrap();
    }

    #[test]
    fn the_picker_and_the_dashboard_order_names_without_regard_to_case() {
        let c = test_conn();
        for (id, name) in [(1, "octo/Zeta"), (2, "octo/alpha"), (3, "octo/Beta")] {
            upsert_repo(&c, &named(id, name)).unwrap();
            set_tracked(&c, id, true).unwrap();
        }
        let expected = ["octo/alpha", "octo/Beta", "octo/Zeta"];
        let picker = known_repos(&c).unwrap();
        assert_eq!(picker.iter().map(|r| &r.name).collect::<Vec<_>>(), expected);
        let dashboard = repo_overview(&c).unwrap();
        assert_eq!(
            dashboard.iter().map(|r| &r.name).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn record_sync_ok_and_err_and_star_backfill() {
        let c = test_conn();
        seed_repo(&c, 1);
        set_tracked(&c, 1, true).unwrap();
        record_sync_err(&c, 1, "boom", Some("2026-08-02T00:00:00Z")).unwrap();
        record_sync_err(&c, 1, "boom again", Some("2026-08-03T00:00:00Z")).unwrap();
        let repos = repos_needing_star_backfill(&c).unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].error_streak, 2);
        assert_eq!(repos[0].last_error.as_deref(), Some("boom again"));

        record_sync_ok(&c, 1, "2026-08-04T00:00:00Z").unwrap();
        let repos = tracked_repos(&c).unwrap();
        assert_eq!(repos[0].error_streak, 0);
        assert_eq!(repos[0].last_error, None);
        assert_eq!(repos[0].backoff_until, None);

        mark_stars_synced(&c, 1).unwrap();
        assert!(repos_needing_star_backfill(&c).unwrap().is_empty());
    }

    #[test]
    fn record_sync_partial_clears_backoff_and_keeps_the_streak() {
        let c = test_conn();
        seed_repo(&c, 1);
        set_tracked(&c, 1, true).unwrap();
        record_sync_err(&c, 1, "boom", Some("2026-08-02T00:00:00Z")).unwrap();
        record_sync_err(&c, 1, "boom again", Some("2026-08-03T00:00:00Z")).unwrap();

        record_sync_partial(&c, 1, "2026-08-04T00:00:00Z", "partial: releases: down").unwrap();

        let repo = &tracked_repos(&c).unwrap()[0];
        assert_eq!(repo.last_synced_at.as_deref(), Some("2026-08-04T00:00:00Z"));
        assert_eq!(repo.last_error.as_deref(), Some("partial: releases: down"));
        assert_eq!(repo.backoff_until, None, "partial data must not back off");
        assert_eq!(repo.error_streak, 2, "a partial must not move the streak");
    }

    #[test]
    fn repo_overview_latest_row_and_event_count() {
        let c = test_conn();
        seed_repo(&c, 1);
        set_tracked(&c, 1, true).unwrap();
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10))).unwrap();
        upsert_stats(&c, 1, "2026-08-02", &snap!(stars: Some(12))).unwrap();
        insert_event(
            &c,
            &NewEvent {
                repo_id: 1,
                date: "2026-08-01".into(),
                title: "t".into(),
                notes: "".into(),
                url: None,
                kind: None,
            },
        )
        .unwrap();
        let overview = repo_overview(&c).unwrap();
        assert_eq!(overview.len(), 1);
        assert_eq!(overview[0].date, Some("2026-08-02".into()));
        assert_eq!(overview[0].stars, Some(12));
        assert_eq!(overview[0].event_count, 1);
    }

    /// The views endpoint answered today and `/repos/{name}` did not: the
    /// newest row holds only traffic, and yesterday's levels are still the
    /// last known ones.
    #[test]
    fn a_newest_row_holding_only_traffic_keeps_the_levels_read_before_it() {
        let c = test_conn();
        seed_repo(&c, 1);
        set_tracked(&c, 1, true).unwrap();
        upsert_stats(
            &c,
            1,
            "2026-08-01",
            &snap!(stars: Some(100), forks: Some(5), watchers: Some(3), issues: Some(0)),
        )
        .unwrap();
        // Each column carries on its own: this day read only the star count.
        upsert_stats(&c, 1, "2026-08-02", &snap!(stars: Some(101))).unwrap();
        upsert_traffic_days(
            &c,
            1,
            TrafficKind::Views,
            &traffic_days(&[("2026-08-03", 5, 3)]),
        )
        .unwrap();

        let row = repo_overview_one(&c, 1).unwrap().unwrap();
        assert_eq!(row.date.as_deref(), Some("2026-08-03"));
        assert_eq!(
            (row.stars, row.forks, row.watchers, row.issues, row.prs),
            // An observed zero stays zero and a column never read stays unknown.
            (Some(101), Some(5), Some(3), Some(0), None)
        );
    }

    #[test]
    fn repo_overview_one_equals_the_all_repos_row() {
        // The single-repo query filters inside the events CTE as well as after
        // it; this pins it to the projection the dashboard already renders,
        // repo by repo, so the two can never drift apart.
        let c = test_conn();
        for id in 1..=3 {
            seed_repo(&c, id);
            set_tracked(&c, id, true).unwrap();
        }
        // Deliberately uneven: repo 1 has history and events, repo 2 has one
        // stats row and no events, repo 3 has never been synced at all.
        upsert_stats(&c, 1, "2026-08-01", &snap!(stars: Some(10), forks: Some(1))).unwrap();
        upsert_stats(
            &c,
            1,
            "2026-08-02",
            &snap!(stars: Some(12), forks: Some(2), watchers: Some(3), issues: Some(4), prs: Some(5)),
        )
        .unwrap();
        upsert_stats(&c, 2, "2026-08-03", &snap!(stars: Some(7))).unwrap();
        for title in ["a", "b"] {
            insert_event(
                &c,
                &NewEvent {
                    repo_id: 1,
                    date: "2026-08-01".into(),
                    title: title.into(),
                    notes: "".into(),
                    url: None,
                    kind: None,
                },
            )
            .unwrap();
        }

        let all = repo_overview(&c).unwrap();
        assert_eq!(all.len(), 3);
        for row in &all {
            assert_eq!(
                repo_overview_one(&c, row.repo_id).unwrap().as_ref(),
                Some(row)
            );
        }
        // Guard against the comparison passing on three identical blank rows.
        assert_eq!(all[0].event_count, 2);
        assert_eq!(all[0].date, Some("2026-08-02".into()));
        assert_eq!(all[1].stars, Some(7));
        assert_eq!(all[2].date, None);
    }

    #[test]
    fn repo_overview_one_is_none_for_a_repo_with_no_page() {
        // 404 semantics: the same predicate the all-repos query applies, so a
        // repo the dashboard does not link to has no page either.
        let c = test_conn();
        seed_repo(&c, 1); // untracked
        seed_repo(&c, 2);
        set_tracked(&c, 2, true).unwrap();
        mark_hidden(&c, &[2]).unwrap(); // tracked, but gone upstream
        seed_repo(&c, 3);
        set_tracked(&c, 3, true).unwrap();

        assert_eq!(repo_overview_one(&c, 1).unwrap(), None);
        assert_eq!(repo_overview_one(&c, 2).unwrap(), None);
        assert_eq!(repo_overview_one(&c, 999).unwrap(), None);
        assert!(repo_overview_one(&c, 3).unwrap().is_some());
        let all = repo_overview(&c).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].repo_id, 3);
    }

    #[test]
    fn events_for_repo_filters_by_kind() {
        let c = test_conn();
        seed_repo(&c, 1);
        insert_event(
            &c,
            &NewEvent {
                repo_id: 1,
                date: "2026-08-01".into(),
                title: "a".into(),
                notes: "".into(),
                url: None,
                kind: Some("release".into()),
            },
        )
        .unwrap();
        insert_event(
            &c,
            &NewEvent {
                repo_id: 1,
                date: "2026-08-02".into(),
                title: "b".into(),
                notes: "".into(),
                url: None,
                kind: Some("post".into()),
            },
        )
        .unwrap();
        let releases = events_for_repo(&c, 1, Some("release")).unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].title, "a");
        assert_eq!(events_for_repo(&c, 1, None).unwrap().len(), 2);
    }

    // ---- dense_series ------------------------------------------------------

    fn values(rows: &[(String, Option<i64>)]) -> Vec<Option<i64>> {
        rows.iter().map(|(_, v)| *v).collect()
    }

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

    // ---- dense_downloads_total / first_observed_date -----------------------

    fn seed_asset(conn: &Connection, repo_id: i64, date: &str, asset: &str, count: i64) {
        upsert_release_assets(
            conn,
            repo_id,
            date,
            &[AssetSnapshot {
                release_tag: "v1".into(),
                asset_name: asset.into(),
                download_count: count,
                created_at: None,
            }],
        )
        .unwrap();
    }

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

    /// A repo-1 asset reading with no upload time: a row written before
    /// watchpost recorded one.
    fn seed_release_asset(conn: &Connection, date: &str, tag: &str, asset: &str, count: i64) {
        seed_uploaded_asset(conn, date, tag, asset, count, None);
    }

    fn seed_uploaded_asset(
        conn: &Connection,
        date: &str,
        tag: &str,
        asset: &str,
        count: i64,
        created_at: Option<&str>,
    ) {
        upsert_release_assets(
            conn,
            1,
            date,
            &[AssetSnapshot {
                release_tag: tag.into(),
                asset_name: asset.into(),
                download_count: count,
                created_at: created_at.map(Into::into),
            }],
        )
        .unwrap();
    }

    /// GitHub's upload-time format for `time` (HH:MM) on `day`.
    fn at(day: &str, time: &str) -> String {
        format!("{day}T{time}:00Z")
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
    fn deleting_a_setting_removes_it_and_a_missing_key_is_not_an_error() {
        let c = test_conn();
        set_setting(&c, SYNC_INTERVAL_KEY, "6h").unwrap();
        assert_eq!(
            get_setting(&c, SYNC_INTERVAL_KEY).unwrap().as_deref(),
            Some("6h")
        );

        delete_setting(&c, SYNC_INTERVAL_KEY).unwrap();
        assert_eq!(get_setting(&c, SYNC_INTERVAL_KEY).unwrap(), None);

        // Deleting again reaches the same state, so it is not a failure.
        delete_setting(&c, SYNC_INTERVAL_KEY).unwrap();
    }

    /// Two keys in one generic table: writing or clearing one must not disturb
    /// the other. This is the property that let the interval skip a migration.
    #[test]
    fn the_interval_and_the_token_are_independent_keys() {
        let c = test_conn();
        set_setting(&c, GITHUB_TOKEN_KEY, "ghp_abcd").unwrap();
        set_setting(&c, SYNC_INTERVAL_KEY, "6h").unwrap();
        delete_setting(&c, SYNC_INTERVAL_KEY).unwrap();
        assert_eq!(
            get_setting(&c, GITHUB_TOKEN_KEY).unwrap().as_deref(),
            Some("ghp_abcd")
        );
    }

    #[test]
    fn a_setting_round_trips_and_overwrites_in_place() {
        let c = test_conn();
        assert_eq!(get_setting(&c, GITHUB_TOKEN_KEY).unwrap(), None);
        set_setting(&c, GITHUB_TOKEN_KEY, "ghp_first").unwrap();
        assert_eq!(
            get_setting(&c, GITHUB_TOKEN_KEY).unwrap().as_deref(),
            Some("ghp_first")
        );
        // Upsert, not a second row: rotating a token must not leave the old one
        // readable in the same table.
        set_setting(&c, GITHUB_TOKEN_KEY, "ghp_second").unwrap();
        assert_eq!(
            get_setting(&c, GITHUB_TOKEN_KEY).unwrap().as_deref(),
            Some("ghp_second")
        );
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    // ---- recent_changes ----------------------------------------------------

    /// `seed_repo` leaves a repo untracked, which the feed filters out. Most
    /// of these tests want a repo the dashboard would actually show.
    fn seed_tracked_repo(conn: &Connection, id: i64) {
        seed_repo(conn, id);
        set_tracked(conn, id, true).unwrap();
    }

    /// The deltas of the one row for `date`, or an empty vec if there is none.
    fn deltas_on(rows: &[RepoChange], date: &str) -> Vec<(ChangeMetric, i64)> {
        rows.iter()
            .find(|r| r.date == date)
            .map(|r| r.deltas.clone())
            .unwrap_or_default()
    }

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

    // ---- portfolio_history_span / latest_downloads_total -------------------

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
