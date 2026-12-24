mod migrations;
pub mod queries;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags};

use crate::errors::DbError;
use crate::state::lock_recover;

pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    /// Open (creating if missing) the sqlite file at `path`, apply pragmas,
    /// back up if there are pending migrations against an existing db, then
    /// migrate to the current schema version.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(|e| DbError::NotWritable(e.to_string()))?;
        }
        let mut conn = Connection::open(path).map_err(map_open_err)?;
        // Before the first pragma: switching to WAL creates the sidecars, and
        // SQLite gives them the mode the database has at that moment.
        restrict_to_owner(path);
        apply_pragmas(&conn)?;
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        migrations::guard_schema_version(v, migrations::MIGRATIONS.len())?;
        if v < migrations::MIGRATIONS.len() as i64 && v > 0 {
            backup_before_migrate(&conn, path, v)?;
        }
        migrations::migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// In-memory db for tests: same pragmas/migrations, no dir creation or
    /// backup (there is nothing on disk to back up).
    pub fn open_in_memory() -> Result<Self, DbError> {
        let mut conn = Connection::open_in_memory()?;
        apply_pragmas(&conn)?;
        migrations::migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// The ONE async bridge. rusqlite is sync; run on the blocking pool so
    /// collector inserts never stall the axum runtime (ghstats blocks the
    /// runtime with a std Mutex inside async fns — deliberate fix).
    pub async fn call<T, F>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = lock_recover(&conn);
            f(&mut guard)
        })
        .await?
    }
}

/// Take the database file, and any sidecars a crash left beside it, away from
/// every other account on the host.
///
/// The setup page stores the GitHub token in the `settings` table in plaintext,
/// and SQLite creates files with the umask's default, normally readable by
/// everyone. Creating the file with the right mode before SQLite opens it was
/// the alternative, but an install from before this has a file already.
///
/// A failure warns rather than stops: a network or FAT mount may have no modes
/// to set, and an app that will not start protects nobody's token.
#[cfg(unix)]
fn restrict_to_owner(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    for suffix in ["", "-wal", "-shm"] {
        let mut file = db_path.as_os_str().to_owned();
        file.push(suffix);
        let file = PathBuf::from(file);
        match std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = %file.display(),
                error = %e,
                "could not restrict the database file to its owner"
            ),
        }
    }
}

/// Windows has no mode bits; a file there takes its directory's access list.
#[cfg(not(unix))]
fn restrict_to_owner(_db_path: &Path) {}

fn apply_pragmas(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL;",
    )?;
    Ok(())
}

/// `Connection::open` reports an unwritable directory (e.g. a bind-mounted
/// data/ owned by another uid) as an opaque sqlite error; surface it as
/// `NotWritable` so main's exit path can print the chown hint.
fn map_open_err(e: rusqlite::Error) -> DbError {
    if e.to_string().contains("unable to open database file") {
        DbError::NotWritable(e.to_string())
    } else {
        DbError::Sqlite(e)
    }
}

const BACKUP_PREFIX: &str = "watchpost.v";
const BACKUP_SUFFIX: &str = ".bak";
const KEEP_BACKUPS: usize = 3;

/// rusqlite backup API (WAL-safe; `fs::copy` is not, since it can read a
/// half-checkpointed file). Name: `watchpost.v{from_v}.{UTC timestamp}.bak`,
/// written next to `db_path`. Prunes down to the newest `KEEP_BACKUPS`.
///
/// The file is created empty with mode 0600 first and SQLite copies into it:
/// it holds the same token the database does, see [`restrict_to_owner`].
///
/// A backup that fails is deleted. It is not a copy of anything, and left in
/// place it would be the newest file in the directory, so pruning would keep it
/// and drop a good one.
pub fn backup_before_migrate(
    conn: &Connection,
    db_path: &Path,
    from_v: i64,
) -> Result<Option<PathBuf>, DbError> {
    let dir = match db_path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup_path = dir.join(format!("{BACKUP_PREFIX}{from_v}.{ts}{BACKUP_SUFFIX}"));
    create_private(
        &backup_path,
        std::fs::OpenOptions::new().create(true).truncate(true),
    )
    .map_err(|e| DbError::Backup(e.to_string()))?;
    if let Err(e) = conn.backup(
        rusqlite::MAIN_DB,
        &backup_path,
        rusqlite::backup::NO_PROGRESS,
    ) {
        // The backup's own error is the one to report, not the clean-up's.
        let _ = std::fs::remove_file(&backup_path);
        return Err(DbError::Backup(e.to_string()));
    }
    tracing::info!(path = %backup_path.display(), "pre-migration backup created");
    prune_backups(dir)?;
    Ok(Some(backup_path))
}

/// `watchpost --backup`: copy the database at `db_path` to the new file
/// `target`, consistently even while another process is writing to it.
///
/// The database is opened as it is, not through [`Db::open`], which would
/// migrate it under the older build that may be serving it. The copy keeps the
/// schema version it was taken at, older or newer than this build's: pages are
/// copied without reading them, and a backup refused over its version would be
/// refused just when an upgrade has gone wrong. Opening the copy as the
/// database is what migrates or refuses it.
///
/// `target` must not exist: a scheduled command that overwrote it would
/// replace a good copy with one of a database lost since. It is created with
/// mode 0600 and deleted again if the copy fails, both for the reasons
/// [`backup_before_migrate`] gives.
///
/// All of that is done on the absolute path. SQLite reads `file:old.db` as a
/// URI for `old.db`, so given that name it wrote over a file nobody had
/// checked. Opening without `SQLITE_OPEN_URI` would not stop it: the bundled
/// library is compiled with URIs on for every open.
pub fn backup_to(db_path: &Path, target: &Path) -> Result<(), DbError> {
    // Without SQLITE_OPEN_CREATE, which would turn a mistyped path into an
    // empty database and a backup of nothing.
    let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_CREATE;
    let conn = Connection::open_with_flags(db_path, flags)
        .map_err(|e| DbError::Backup(format!("cannot open {}: {e}", db_path.display())))?;
    let cannot_create =
        |e: std::io::Error| DbError::Backup(format!("cannot create {}: {e}", target.display()));
    let file = std::path::absolute(target).map_err(cannot_create)?;
    create_private(&file, std::fs::OpenOptions::new().create_new(true)).map_err(cannot_create)?;
    if let Err(e) = conn.backup(rusqlite::MAIN_DB, &file, rusqlite::backup::NO_PROGRESS) {
        // The backup's own error is the one to report, not the clean-up's.
        let _ = std::fs::remove_file(&file);
        return Err(DbError::Backup(e.to_string()));
    }
    Ok(())
}

/// Open `path` for writing the way `options` says to create it, readable and
/// writable only by its owner where the platform has modes.
fn create_private(path: &Path, options: &mut std::fs::OpenOptions) -> std::io::Result<()> {
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options.open(path).map(|_| ())
}

/// Keep only the newest `KEEP_BACKUPS` backup files in `dir`.
///
/// Age comes from the embedded timestamp, not from the whole filename: the
/// name leads with the schema version it was taken at, and `v10` sorts before
/// `v2`, so ordering by name would start discarding a v10 database's newest
/// backups while stale v2 ones survived. A file whose name carries no
/// timestamp has no knowable age and goes first.
fn prune_backups(dir: &Path) -> Result<(), DbError> {
    let mut backups: Vec<(Option<String>, String, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|e| DbError::Backup(e.to_string()))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?.to_owned();
            if !(name.starts_with(BACKUP_PREFIX) && name.ends_with(BACKUP_SUFFIX)) {
                return None;
            }
            let ts = backup_timestamp(&name).map(str::to_owned);
            Some((ts, name, path))
        })
        .collect();
    // `None` sorts before `Some`, so the undatable files are the first to go;
    // the name breaks ties within a timestamp (two versions migrated in the
    // same second).
    backups.sort();
    if backups.len() > KEEP_BACKUPS {
        for (_, _, old) in &backups[..backups.len() - KEEP_BACKUPS] {
            std::fs::remove_file(old).map_err(|e| DbError::Backup(e.to_string()))?;
        }
    }
    Ok(())
}

/// The `YYYYMMDDTHHMMSSZ` segment of a backup filename, if it has one.
///
/// Matched by shape rather than by position, so it keeps working if the name
/// ever grows another dotted segment.
fn backup_timestamp(name: &str) -> Option<&str> {
    name.split('.').find(|seg| {
        let b = seg.as_bytes();
        b.len() == 16
            && b[8] == b'T'
            && b[15] == b'Z'
            && b[..8].iter().all(u8::is_ascii_digit)
            && b[9..15].iter().all(u8::is_ascii_digit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_creates_dir_and_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/watchpost.db");
        let db = Db::open(&path).unwrap();
        let v: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, migrations::MIGRATIONS.len() as i64);
    }

    #[test]
    fn fresh_db_needs_no_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        Db::open(&path).unwrap();
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .collect();
        assert!(backups.is_empty(), "fresh db must not be backed up");
    }

    /// The other half of `fresh_db_needs_no_backup`: a database with rows in
    /// it is copied before its schema is touched, so a migration that goes
    /// wrong is recoverable.
    #[test]
    fn an_outdated_database_is_backed_up_before_migrating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_pragmas(&conn).unwrap();
            migrations::run_migrations(&mut conn, &migrations::MIGRATIONS[..1]).unwrap();
        }

        Db::open(&path).unwrap();

        let backups: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(BACKUP_SUFFIX))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert!(
            backups[0].starts_with("watchpost.v1."),
            "the backup must name the version it was taken at: {backups:?}"
        );
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The token the setup page saves is in this file in plaintext, and in the
    /// sidecars until a checkpoint.
    #[cfg(unix)]
    #[test]
    fn a_new_database_and_its_sidecars_are_readable_only_by_their_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        let _db = Db::open(&path).unwrap();
        for file in ["watchpost.db", "watchpost.db-wal", "watchpost.db-shm"] {
            assert_eq!(mode(&dir.path().join(file)), 0o600, "{file}");
        }
    }

    /// The upgrade path: a world-readable database is tightened when it is
    /// opened, and so is the copy taken before its schema changes.
    #[cfg(unix)]
    #[test]
    fn opening_an_older_world_readable_database_restricts_it_and_its_backup() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            apply_pragmas(&conn).unwrap();
            migrations::run_migrations(&mut conn, &migrations::MIGRATIONS[..1]).unwrap();
            conn.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
                .unwrap();
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _db = Db::open(&path).unwrap();

        assert_eq!(mode(&path), 0o600);
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.to_string_lossy().ends_with(BACKUP_SUFFIX))
            .expect("an outdated database is backed up");
        assert_eq!(mode(&backup), 0o600);
        // Copying into a file that already exists still copies the data.
        let repos: i64 = Connection::open(&backup)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM repos", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repos, 1);
    }

    /// A downgraded binary must stop at the door rather than serve a schema it
    /// does not know.
    #[test]
    fn open_refuses_a_database_written_by_a_newer_build() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        Db::open(&path).unwrap();
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();

        let err = match Db::open(&path) {
            Ok(_) => panic!("a newer schema must not open"),
            Err(e) => e,
        };
        assert!(
            matches!(err, DbError::SchemaTooNew { found: 99, .. }),
            "{err}"
        );
    }

    #[tokio::test]
    async fn call_runs_on_blocking_pool_and_returns_result() {
        let db = Db::open_in_memory().unwrap();
        let n: i64 = db
            .call(|conn| {
                conn.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])?;
                conn.query_row("SELECT COUNT(*) FROM repos", [], |r| r.get(0))
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn backup_before_migrate_keeps_newest_three() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("watchpost.db");
        let conn = Connection::open(&db_path).unwrap();
        apply_pragmas(&conn).unwrap();

        // Four pre-existing fake backups, oldest to newest by embedded timestamp.
        let fake_names = [
            "watchpost.v1.20260101T000000Z.bak",
            "watchpost.v1.20260102T000000Z.bak",
            "watchpost.v1.20260103T000000Z.bak",
            "watchpost.v1.20260104T000000Z.bak",
        ];
        for name in fake_names {
            std::fs::write(dir.path().join(name), b"fake").unwrap();
        }

        let created = backup_before_migrate(&conn, &db_path, 1).unwrap();
        assert!(created.is_some());

        let mut remaining: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(BACKUP_PREFIX) && n.ends_with(BACKUP_SUFFIX))
            .collect();
        remaining.sort();

        // 4 fake + 1 new = 5, pruned to newest 3 -> the two oldest fakes are gone.
        assert_eq!(remaining.len(), KEEP_BACKUPS);
        assert!(!remaining.contains(&fake_names[0].to_string()));
        assert!(!remaining.contains(&fake_names[1].to_string()));
        assert!(remaining.contains(&fake_names[3].to_string()));
    }

    /// A database another process holds locked cannot be read, so its backup
    /// fails; the half-written file must not count as one of the three kept.
    #[test]
    fn a_failed_backup_leaves_no_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("watchpost.db");
        // Default journal mode, where an exclusive lock blocks readers too.
        let holder = Connection::open(&db_path).unwrap();
        holder
            .execute_batch("CREATE TABLE t (a); BEGIN EXCLUSIVE;")
            .unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        let err = backup_before_migrate(&conn, &db_path, 1).unwrap_err();

        assert!(matches!(err, DbError::Backup(_)), "{err}");
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(BACKUP_PREFIX) && n.ends_with(BACKUP_SUFFIX))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Taken while the app has the database open and its newest rows are still
    /// in the WAL, which is where copying the file would lose them.
    #[tokio::test]
    async fn a_backup_of_an_open_database_holds_its_newest_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        let out = tempfile::tempdir().unwrap();
        let copy = out.path().join("copy.db");
        let db = Db::open(&path).unwrap();
        db.call(|c| {
            c.execute("INSERT INTO repos (id, name) VALUES (1, 'o/r')", [])
                .map_err(DbError::from)
        })
        .await
        .unwrap();
        assert!(std::fs::metadata(dir.path().join("watchpost.db-wal")).is_ok_and(|m| m.len() > 0));

        backup_to(&path, &copy).unwrap();

        // One file, complete without a sidecar beside it.
        assert_eq!(file_names(out.path()), ["copy.db"]);
        #[cfg(unix)]
        assert_eq!(mode(&copy), 0o600);
        // It opens as the app's database, which is what restoring it means.
        let restored = Db::open(&copy).unwrap();
        let name: String = restored
            .call(|c| {
                c.query_row("SELECT name FROM repos WHERE id = 1", [], |r| r.get(0))
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
        assert_eq!(name, "o/r");
    }

    #[test]
    fn a_backup_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        let copy = dir.path().join("copy.db");
        Db::open(&path).unwrap();
        std::fs::write(&copy, b"an earlier backup").unwrap();

        // The database itself is the worst file to be given as the target.
        for target in [&copy, &path] {
            let before = std::fs::read(target).unwrap();
            let err = backup_to(&path, target).unwrap_err();
            assert!(matches!(err, DbError::Backup(_)), "{err}");
            assert_eq!(std::fs::read(target).unwrap(), before);
        }
    }

    /// Neither the database nor its copy is migrated: the build serving it may
    /// be the older one, and a newer schema is copied without being understood.
    #[test]
    fn a_backup_keeps_the_schema_version_it_was_taken_at() {
        let version = |path: &Path| -> i64 {
            Connection::open(path)
                .unwrap()
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap()
        };
        for v in [1, 99] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("watchpost.db");
            let copy = dir.path().join("copy.db");
            let mut conn = Connection::open(&path).unwrap();
            apply_pragmas(&conn).unwrap();
            migrations::run_migrations(&mut conn, &migrations::MIGRATIONS[..1]).unwrap();
            conn.pragma_update(None, "user_version", v).unwrap();
            drop(conn);

            backup_to(&path, &copy).unwrap();

            assert_eq!((version(&path), version(&copy)), (v, v));
            assert_eq!(file_names(dir.path()), ["copy.db", "watchpost.db"]);
        }
    }

    /// An empty database made on the spot would read as a successful backup.
    #[test]
    fn a_backup_of_a_missing_database_fails_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();

        let err = backup_to(&dir.path().join("typo.db"), &dir.path().join("copy.db")).unwrap_err();

        assert!(err.to_string().contains("typo.db"), "{err}");
        assert!(file_names(dir.path()).is_empty());
    }

    #[test]
    fn a_failed_copy_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchpost.db");
        std::fs::write(&path, b"not a database, but long enough to be read as one").unwrap();

        let err = backup_to(&path, &dir.path().join("copy.db")).unwrap_err();

        assert!(matches!(err, DbError::Backup(_)), "{err}");
        assert_eq!(file_names(dir.path()), ["watchpost.db"]);
    }

    /// Sorting whole filenames orders `v10` before `v2`, which prunes a
    /// database's newest backups first the moment the schema reaches v10. The
    /// embedded timestamp is what decides age.
    #[test]
    fn pruning_is_chronological_across_schema_versions() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            "watchpost.v2.20260101T000000Z.bak",  // oldest
            "watchpost.v10.20260102T000000Z.bak", // lexicographically first
            "watchpost.v2.20260103T000000Z.bak",
            "watchpost.v10.20260104T000000Z.bak", // newest
            "watchpost.vX.bak",                   // no timestamp: age unknown
        ];
        for name in names {
            std::fs::write(dir.path().join(name), b"fake").unwrap();
        }

        prune_backups(dir.path()).unwrap();

        let remaining: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();

        assert_eq!(remaining.len(), KEEP_BACKUPS, "{remaining:?}");
        assert!(!remaining.contains(&names[4].to_string()), "{remaining:?}");
        assert!(!remaining.contains(&names[0].to_string()), "{remaining:?}");
        for kept in &names[1..4] {
            assert!(remaining.contains(&kept.to_string()), "{remaining:?}");
        }
    }
}
