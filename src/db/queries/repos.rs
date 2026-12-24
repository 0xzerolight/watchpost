//! The `repos` table: discovery, tracking and sync state, and the overview rows
//! the dashboard lists.

use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::errors::DbError;
use crate::types::{GhRepo, Metric, RepoOverview, RepoRow};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{count_rows, seed_repo, snap, test_conn, traffic_days};
    use crate::db::queries::{insert_event, upsert_stats, upsert_traffic_days};
    use crate::types::{NewEvent, StatSnapshot, TrafficKind};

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
}
