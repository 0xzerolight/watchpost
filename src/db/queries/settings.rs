//! Runtime settings: the key/value rows the setup and settings pages save.

use rusqlite::{Connection, OptionalExtension};

use crate::errors::DbError;

// A new settings key is one more const here and no migration: v3 made the
// `settings` table generic so a further runtime setting costs nothing, and a
// database-only key such as `landing_page` needs nothing else. A key that also
// reads a `WATCHPOST_*` variable needs a `Config` field, its `from_env` parse, a
// `redacted_summary` line, a `resolve_*` precedence fn, an `.env.example` entry
// and a doctor line. `Config` has no `Default`, so every test that writes a
// `Config { … }` literal (`tests/common/mod.rs`, three unit-test modules) needs it too.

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::test_support::test_conn;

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
}
