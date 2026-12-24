//! `watchpost --backup <path>` as a user runs it: the real binary, its exit
//! code and what it prints. What the copy itself guarantees is proved beside
//! `backup_to` in `src/db/mod.rs`.

use std::path::Path;
use std::process::{Command, Output};

use watchpost::db::Db;

/// Run the binary in `dir`, on the database `dir/watchpost.db`.
///
/// `dir` is a temporary directory, so no `.env` lies above it. The token and the
/// API base lead nowhere: were the flag ever missed, the server that would then
/// start could not reach GitHub.
fn backup(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_watchpost"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("WATCHPOST_GITHUB_TOKEN", "t")
        .env("WATCHPOST_GITHUB_API_BASE", "http://127.0.0.1:1/")
        .env("WATCHPOST_DB_PATH", dir.join("watchpost.db"))
        .output()
        .unwrap()
}

#[test]
fn the_command_copies_the_configured_database_and_refuses_to_do_it_twice() {
    let dir = tempfile::tempdir().unwrap();
    let _serving = Db::open(&dir.path().join("watchpost.db")).unwrap();

    let first = backup(dir.path(), &["--backup", "copy.db"]);

    assert!(first.status.success(), "{first:?}");
    assert_eq!(
        String::from_utf8_lossy(&first.stdout),
        "backup written to copy.db\n"
    );
    Db::open(&dir.path().join("copy.db")).unwrap();

    let second = backup(dir.path(), &["--backup", "copy.db"]);

    assert_eq!(second.status.code(), Some(1), "{second:?}");
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(
        said.starts_with("backup failed: cannot create copy.db"),
        "{said}"
    );
}

/// SQLite's own spelling of a path must not lead it to a file other than the
/// one that was checked and made private.
#[cfg(unix)]
#[test]
fn a_target_spelled_as_a_uri_is_an_ordinary_file_name() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    Db::open(&dir.path().join("watchpost.db")).unwrap();
    let old = dir.path().join("old.db");
    std::fs::write(&old, b"an earlier backup").unwrap();

    for name in ["file:old.db", "file:new.db"] {
        let out = backup(dir.path(), &["--backup", name]);
        assert!(out.status.success(), "{out:?}");
        let copy = dir.path().join(name);
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
        Db::open(&copy).unwrap();
    }

    assert_eq!(std::fs::read(&old).unwrap(), b"an earlier backup");
    assert!(!dir.path().join("new.db").exists());
}

#[test]
fn a_backup_without_a_path_says_how_to_give_one() {
    let dir = tempfile::tempdir().unwrap();

    let out = backup(dir.path(), &["--backup"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("watchpost --backup <path>"), "{said}");
    assert!(!dir.path().join("watchpost.db").exists());
}
