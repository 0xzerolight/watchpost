//! Fixtures and row readers the query families' unit tests share.

use rusqlite::{Connection, params};

use super::{set_tracked, upsert_referrers, upsert_release_assets};
use crate::types::{AssetSnapshot, ChangeMetric, PopularDay, RepoChange, TrafficDay};

pub(super) fn test_conn() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    super::super::apply_pragmas(&conn).unwrap();
    super::super::migrations::migrate(&mut conn).unwrap();
    conn
}

pub(super) fn seed_repo(conn: &Connection, id: i64) {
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
pub(super) use snap;

pub(super) fn traffic_days(rows: &[(&str, i64, i64)]) -> Vec<TrafficDay> {
    rows.iter()
        .map(|(d, c, u)| TrafficDay {
            timestamp: format!("{d}T00:00:00Z"),
            count: *c,
            uniques: *u,
        })
        .collect()
}

pub(super) fn count_rows(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

pub(super) fn days_ago(n: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(n))
        .format("%Y-%m-%d")
        .to_string()
}

/// One referrer reading: GitHub's rolling 14-day `count` as of `date`.
pub(super) fn seed_referrer(conn: &Connection, date: &str, name: &str, count: i64, uniques: i64) {
    let row = PopularDay {
        name: name.into(),
        title: None,
        count,
        uniques,
    };
    upsert_referrers(conn, 1, date, &[row]).unwrap();
}

pub(super) fn values(rows: &[(String, Option<i64>)]) -> Vec<Option<i64>> {
    rows.iter().map(|(_, v)| *v).collect()
}

pub(super) fn seed_asset(conn: &Connection, repo_id: i64, date: &str, asset: &str, count: i64) {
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

/// A repo-1 asset reading with no upload time: a row written before
/// watchpost recorded one.
pub(super) fn seed_release_asset(
    conn: &Connection,
    date: &str,
    tag: &str,
    asset: &str,
    count: i64,
) {
    seed_uploaded_asset(conn, date, tag, asset, count, None);
}

pub(super) fn seed_uploaded_asset(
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
pub(super) fn at(day: &str, time: &str) -> String {
    format!("{day}T{time}:00Z")
}

/// `seed_repo` leaves a repo untracked, which the feed filters out. Most
/// of these tests want a repo the dashboard would actually show.
pub(super) fn seed_tracked_repo(conn: &Connection, id: i64) {
    seed_repo(conn, id);
    set_tracked(conn, id, true).unwrap();
}

/// The deltas of the one row for `date`, or an empty vec if there is none.
pub(super) fn deltas_on(rows: &[RepoChange], date: &str) -> Vec<(ChangeMetric, i64)> {
    rows.iter()
        .find(|r| r.date == date)
        .map(|r| r.deltas.clone())
        .unwrap_or_default()
}
