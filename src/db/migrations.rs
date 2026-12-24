use rusqlite::Connection;

use crate::errors::DbError;

/// A migration takes the current transaction and mutates schema/data.
/// Kept as a plain `fn` pointer (not a closure) so `MIGRATIONS` can be a
/// `const` array — migrations never need captured state.
pub type Migration = fn(&rusqlite::Transaction) -> Result<(), DbError>;

/// Append-only: a schema change is a new `migrate_vN` at the end. Never edit
/// one that has shipped, because deployed databases have already run it and
/// will not run it again. An upgrade runs every pending one and bumps
/// `user_version` in a single transaction, and an older binary refuses the
/// database from then on.
pub const MIGRATIONS: &[Migration] = &[
    migrate_v1, migrate_v2, migrate_v3, migrate_v4, migrate_v5, migrate_v6, migrate_v7,
];

/// Run all pending migrations against `conn`, bringing `PRAGMA user_version`
/// up to `MIGRATIONS.len()`. All or nothing: see [`run_migrations`].
pub fn migrate(conn: &mut Connection) -> Result<(), DbError> {
    run_migrations(conn, MIGRATIONS)
}

/// Every pending migration commits together or not at all.
///
/// One transaction per migration was the rejected alternative. A failure at
/// the second then left the file at an intermediate version, so under Docker's
/// `restart: unless-stopped` each attempt backed that version up again and
/// pruning, which keeps three, soon deleted the only copy from before the
/// upgrade.
pub(crate) fn run_migrations(
    conn: &mut Connection,
    migrations: &[Migration],
) -> Result<(), DbError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    guard_schema_version(version, migrations.len())?;
    let newest = migrations.len() as i64;
    if version == newest {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for (idx, m) in migrations.iter().enumerate() {
        let target = idx as i64 + 1;
        if version < target {
            tracing::info!("migrating db to v{target}");
            m(&tx).map_err(|e| DbError::Migration {
                version: target,
                source: Box::new(e),
            })?;
        }
    }
    tx.pragma_update(None, "user_version", newest)?;
    tx.commit()?; // DDL + version bump atomic
    Ok(())
}

/// Refuse a database a newer build wrote.
///
/// Migrations only run forward, so an older binary meeting a newer schema
/// would find nothing to do and then serve queries against a shape it does not
/// know — a silent half-working install, and one that keeps writing to a file
/// the newer build still considers current. Refusing to open is the only
/// honest answer, and the message names the fix.
///
/// Checked by `Db::open` before it touches the file and here, which is what
/// the in-memory and test paths go through.
pub(crate) fn guard_schema_version(found: i64, supported: usize) -> Result<(), DbError> {
    if found > supported as i64 {
        return Err(DbError::SchemaTooNew {
            found,
            supported: supported as i64,
        });
    }
    Ok(())
}

fn migrate_v1(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch(
        "CREATE TABLE repos (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  description TEXT, homepage TEXT,
  archived INTEGER NOT NULL DEFAULT 0, fork INTEGER NOT NULL DEFAULT 0,
  tracked INTEGER NOT NULL DEFAULT 0,
  hidden INTEGER NOT NULL DEFAULT 0,
  stars_synced INTEGER NOT NULL DEFAULT 0,
  last_synced_at TEXT, last_error TEXT,
  error_streak INTEGER NOT NULL DEFAULT 0, backoff_until TEXT);

CREATE TABLE repo_stats (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL,
  stars INTEGER, forks INTEGER, watchers INTEGER, issues INTEGER, prs INTEGER,
  views_count INTEGER, views_uniques INTEGER, clones_count INTEGER, clones_uniques INTEGER,
  -- NULL = not observed, 0 = observed zero. Missing days render as gaps (rate metrics);
  -- cumulative columns (stars, and release_assets.download_count) carry forward at render (rule 3).
  PRIMARY KEY (repo_id, date));

CREATE TABLE repo_referrers (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL, referrer TEXT NOT NULL,
  count INTEGER NOT NULL DEFAULT 0, uniques INTEGER NOT NULL DEFAULT 0,
  count_delta INTEGER NOT NULL DEFAULT 0, uniques_delta INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (repo_id, date, referrer));

CREATE TABLE repo_popular_paths (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL, path TEXT NOT NULL, title TEXT,
  count INTEGER NOT NULL DEFAULT 0, uniques INTEGER NOT NULL DEFAULT 0,
  count_delta INTEGER NOT NULL DEFAULT 0, uniques_delta INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (repo_id, date, path));

CREATE TABLE release_assets (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL, release_tag TEXT NOT NULL, asset_name TEXT NOT NULL,
  download_count INTEGER NOT NULL,
  PRIMARY KEY (repo_id, date, release_tag, asset_name));

CREATE TABLE events (
  id INTEGER PRIMARY KEY,
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL,
  title TEXT NOT NULL,
  notes TEXT NOT NULL DEFAULT '',
  url TEXT,
  kind TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);

CREATE INDEX idx_events_repo_date    ON events(repo_id, date);
CREATE INDEX idx_events_kind         ON events(kind) WHERE kind IS NOT NULL;
CREATE INDEX idx_repo_stats_date     ON repo_stats(date);
CREATE INDEX idx_referrers_repo_date ON repo_referrers(repo_id, date);
CREATE INDEX idx_paths_repo_date     ON repo_popular_paths(repo_id, date);
CREATE INDEX idx_assets_series       ON release_assets(repo_id, release_tag, asset_name, date);
CREATE INDEX idx_repos_tracked       ON repos(tracked, hidden);",
    )?;
    Ok(())
}

/// v2 — index the traffic tables the way they are actually read.
///
/// `idx_repo_stats_date` indexed `date` alone and served nothing: every read of
/// `repo_stats` leads with `repo_id`, which the `(repo_id, date)` primary key
/// already covers. It only cost the collector a write per row per cycle.
///
/// What replaces it is keyed `(repo_id, key, date)`, the order the delta
/// `UPDATE`'s `LAG` partitions in: by `(repo_id, key)`, ordered by `date`. The existing `(repo_id, date)` indexes stay — that `UPDATE`'s
/// outer half still filters a trailing date window per repo.
fn migrate_v2(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch(
        "DROP INDEX IF EXISTS idx_repo_stats_date;

CREATE INDEX IF NOT EXISTS idx_referrers_repo_key_date ON repo_referrers(repo_id, referrer, date);
CREATE INDEX IF NOT EXISTS idx_paths_repo_key_date     ON repo_popular_paths(repo_id, path, date);",
    )?;
    Ok(())
}

/// v3 — key/value settings the running app writes for itself.
///
/// The GitHub token is the only key today. It has to live somewhere the next
/// boot reads back, and the container cannot write the bind-mounted `.env` it
/// was started with, so the database is the only durable surface the setup
/// page has. Generic on purpose: a second runtime setting should not cost a
/// second migration.
fn migrate_v3(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch(
        "CREATE TABLE settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL);",
    )?;
    Ok(())
}

/// v4 — daily GHCR container pull counts, scraped from the public package
/// page. One cumulative value per repo per day; an unobserved day has no row
/// (carry-forward happens at render). No extra index: every read leads
/// `repo_id` then ranges `date` — the primary key's own order (the v2 lesson).
fn migrate_v4(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch(
        "CREATE TABLE container_pulls (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL,
  pull_count INTEGER NOT NULL,
  PRIMARY KEY (repo_id, date));",
    )?;
    Ok(())
}

/// v5 — when GitHub says each release asset was uploaded: the one fact that
/// tells a new upload, which started from zero, from a renamed asset, which
/// arrives under its new name already holding its count. Without it the
/// download growth figures treated every asset's first reading as a baseline,
/// and a day's row is that day's last reading, so a new release lost its whole
/// first day. Nullable: a row written before this version was never observed
/// with it, and a sync stamps each still-listed asset's earlier rows (see
/// `queries::upsert_release_assets`). No index: the reads that use it already
/// go through the primary key or `idx_assets_series`.
fn migrate_v5(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch("ALTER TABLE release_assets ADD COLUMN created_at TEXT;")?;
    Ok(())
}

/// v6 — the days each repo's release list was read, empty lists included.
///
/// `release_assets` holds a row per listed asset, so a read that lists none
/// left nothing behind and looked like a day nobody read: an observed zero
/// stored as "not observed". A repo's last deleted release therefore stayed in
/// its download total for good, and its first release had no previous reading
/// to be newer than, so its first day could be taken for a baseline.
///
/// A row per read rather than a placeholder asset with a count of zero, which
/// every reader of the asset rows and the JSON export would have had to know
/// and skip. Backfilled from the days that do hold assets; an empty read made
/// before this version left no trace to recover.
///
/// The three indexes dropped here served nothing. Two are prefixes of their
/// own table's primary key, and every query on an event's kind also names the
/// repo, which `idx_events_repo_date` serves. Not worth a one-way upgrade on
/// their own, so they went with this one.
fn migrate_v6(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch(
        "CREATE TABLE release_readings (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  date TEXT NOT NULL,
  PRIMARY KEY (repo_id, date));

INSERT INTO release_readings (repo_id, date)
  SELECT DISTINCT repo_id, date FROM release_assets;

DROP INDEX idx_referrers_repo_date;
DROP INDEX idx_paths_repo_date;
DROP INDEX idx_events_kind;",
    )?;
    Ok(())
}

/// v7 — the releases GitHub lists for each repo, for the timeline.
///
/// `release_assets` could not answer for them: it holds no publish date and no
/// link, and a release without assets has no row there at all. This table is
/// GitHub's current list and not a history, so each read replaces a repo's rows
/// (see `queries::replace_releases`) and a deleted release leaves. Copying
/// releases into `events` was rejected: the copies would have to be kept in
/// step with GitHub and with the user's edits to them.
fn migrate_v7(tx: &rusqlite::Transaction) -> Result<(), DbError> {
    tx.execute_batch(
        "CREATE TABLE releases (
  repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  id INTEGER NOT NULL,
  date TEXT NOT NULL,
  tag TEXT NOT NULL, name TEXT, url TEXT,
  prerelease INTEGER NOT NULL,
  PRIMARY KEY (repo_id, id));",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_names(c: &Connection) -> Vec<String> {
        let mut stmt = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn fresh_db_migrates_to_current() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
        // spot-check schema exists
        c.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
            .unwrap();
    }
    #[test]
    fn migrate_twice_is_noop() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        migrate(&mut c).unwrap(); // must not error (CREATE TABLE would collide if re-run)
    }
    /// The upgrade path, which is the one that can go wrong: a v1 database
    /// keeps its rows, loses the index that served nothing, and gains the two
    /// the traffic queries read through.
    #[test]
    fn v2_swaps_the_indexes_on_a_v1_database() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        run_migrations(&mut c, &MIGRATIONS[..1]).unwrap();
        c.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
            .unwrap();
        assert!(index_names(&c).iter().any(|n| n == "idx_repo_stats_date"));

        migrate(&mut c).unwrap();

        let names = index_names(&c);
        assert!(
            !names.iter().any(|n| n == "idx_repo_stats_date"),
            "the unused index survived: {names:?}"
        );
        for wanted in ["idx_referrers_repo_key_date", "idx_paths_repo_key_date"] {
            assert!(
                names.iter().any(|n| n == wanted),
                "{wanted} missing: {names:?}"
            );
        }

        // Every pending migration ran, not just v2: this test opens a v1
        // database and `migrate` always brings one all the way forward.
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
        let repos: i64 = c
            .query_row("SELECT COUNT(*) FROM repos", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repos, 1, "the upgrade dropped data");
    }

    #[test]
    fn a_fresh_database_gets_the_v2_indexes_too() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();

        let names = index_names(&c);
        assert!(
            !names.iter().any(|n| n == "idx_repo_stats_date"),
            "{names:?}"
        );
        assert!(
            names.iter().any(|n| n == "idx_referrers_repo_key_date"),
            "{names:?}"
        );
        assert!(
            names.iter().any(|n| n == "idx_paths_repo_key_date"),
            "{names:?}"
        );
    }

    #[test]
    fn a_schema_from_a_newer_build_is_refused() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();

        let err = migrate(&mut c).unwrap_err();
        assert!(
            matches!(err, DbError::SchemaTooNew { found: 99, supported }
                if supported == MIGRATIONS.len() as i64),
            "{err}"
        );
        assert!(err.to_string().contains("upgrade watchpost"), "{err}");
    }

    #[test]
    fn v3_adds_the_settings_table() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        c.execute("INSERT INTO settings (key, value) VALUES ('k', 'v')", [])
            .unwrap();
    }

    #[test]
    fn v4_adds_the_container_pulls_table() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        c.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
            .unwrap();
        c.execute(
            "INSERT INTO container_pulls (repo_id, date, pull_count) VALUES (1, '2026-08-19', 5)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn v5_adds_an_unobserved_upload_time_to_existing_asset_rows() {
        // A v4 reading keeps its count and reads NULL, "not observed", rather
        // than a made-up upload time.
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        run_migrations(&mut c, &MIGRATIONS[..4]).unwrap();
        c.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
            .unwrap();
        c.execute(
            "INSERT INTO release_assets (repo_id, date, release_tag, asset_name, download_count)
             VALUES (1, '2026-10-10', 'v1', 'app.bin', 11)",
            [],
        )
        .unwrap();

        migrate(&mut c).unwrap();

        let (count, created_at): (i64, Option<String>) = c
            .query_row(
                "SELECT download_count, created_at FROM release_assets",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, created_at), (11, None));
    }

    /// The days that hold assets are the only ones an older build left a trace
    /// of, one reading each however many assets were listed.
    #[test]
    fn v6_records_the_days_a_v5_database_read_releases_on() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        run_migrations(&mut c, &MIGRATIONS[..5]).unwrap();
        c.execute_batch(
            "INSERT INTO repos (id, name) VALUES (1, 'o/r'), (2, 'o/none');
             INSERT INTO release_assets
                 (repo_id, date, release_tag, asset_name, download_count, created_at)
             VALUES (1, '2026-10-10', 'v1', 'a.bin', 11, '2026-10-01T10:00:00Z'),
                    (1, '2026-10-10', 'v1', 'b.bin', 4, NULL),
                    (1, '2026-10-12', 'v1', 'a.bin', 13, '2026-10-01T10:00:00Z');",
        )
        .unwrap();

        migrate(&mut c).unwrap();

        let days: Vec<(i64, String)> = c
            .prepare("SELECT repo_id, date FROM release_readings ORDER BY date")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            days,
            [(1, "2026-10-10".to_owned()), (1, "2026-10-12".to_owned())]
        );
        // The assets themselves are untouched.
        let (rows, sum): (i64, i64) = c
            .query_row(
                "SELECT COUNT(*), SUM(download_count) FROM release_assets",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rows, sum), (3, 28));
        let names = index_names(&c);
        for gone in [
            "idx_referrers_repo_date",
            "idx_paths_repo_date",
            "idx_events_kind",
        ] {
            assert!(!names.iter().any(|n| n == gone), "{gone}: {names:?}");
        }
    }

    #[test]
    fn v7_adds_the_releases_table() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut c).unwrap();
        c.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
            .unwrap();
        // A release that was never named and has no usable link is still one.
        c.execute(
            "INSERT INTO releases (repo_id, id, date, tag, prerelease)
             VALUES (1, 9, '2026-08-19', 'v1', 0)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn failed_migration_rolls_back() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        let bad: super::Migration = |_tx| Err(crate::errors::DbError::Backup("boom".into()));
        let r = run_migrations(&mut c, &[bad]);
        assert!(r.is_err());
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 0); // version unchanged — nothing partial
    }

    /// An upgrade that fails halfway leaves the database exactly as it was, so
    /// the next attempt starts from, and backs up, the same version.
    #[test]
    fn a_failing_migration_undoes_the_ones_that_ran_before_it() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        run_migrations(&mut c, &MIGRATIONS[..1]).unwrap();
        let bad: super::Migration = |_tx| Err(crate::errors::DbError::Backup("boom".into()));

        let err = run_migrations(&mut c, &[migrate_v1, migrate_v2, migrate_v3, bad]).unwrap_err();

        assert!(
            matches!(err, DbError::Migration { version: 4, .. }),
            "{err}"
        );
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 1);
        // v2 dropped this index and v3 created a table; neither happened.
        assert!(index_names(&c).iter().any(|n| n == "idx_repo_stats_date"));
        let settings: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'settings'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(settings, 0);

        // And the file is still upgradeable once the migration is fixed.
        migrate(&mut c).unwrap();
    }
}
