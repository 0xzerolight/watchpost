//! The user's events, the repo's releases, and the timeline that merges them.

use rusqlite::{Connection, params};

use crate::errors::DbError;
use crate::types::{Event, EventSource, NewEvent, Release};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::{seed_repo, test_conn};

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
}
