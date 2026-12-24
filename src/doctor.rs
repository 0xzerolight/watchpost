//! `watchpost --doctor`: a one-shot self-check that answers "why is this
//! install not collecting anything?" without a debugger or a sqlite shell.
//!
//! Probing and rendering are split so the report can be tested without a
//! process exit or a captured stdout: [`probe_db`] and
//! [`crate::gh_client::GhClient::check_token`] gather, [`doctor_report`]
//! renders and decides pass/fail, and [`run_doctor`] is the thin wiring that
//! prints and maps the verdict onto an exit code.

use std::process::ExitCode;

use chrono_tz::Tz;

use crate::config::{Config, TokenSource, resolve_token, token_last4};
use crate::db::Db;
use crate::db::queries;
use crate::errors::{DbError, GhError};
use crate::gh_client::{GhClient, RateLimitInfo};
use crate::schedule::{Schedule, ScheduleSource, resolve_schedule};
use crate::types::RepoRow;

/// Every table the schema owns, in the order the report lists them.
const TABLES: &[&str] = &[
    "repos",
    "repo_stats",
    "repo_referrers",
    "repo_popular_paths",
    "releases",
    "release_assets",
    "release_readings",
    "container_pulls",
    "events",
    "settings",
];

/// How much of a stored `last_error` the per-repo table shows. Long GitHub
/// error bodies would otherwise swamp the report.
const ERROR_CAP: usize = 60;

const SCOPE_HINT: &str = "  hint: watchpost needs a fine-grained PAT with Repository permissions \
     Metadata: read (repo list), Administration: read (traffic views/clones/referrers/paths), \
     Contents: read (releases) and Pull requests: read (open PR count).\n  \
     A token missing one of these authenticates fine but returns 403 on that call alone — without \
     Administration: read, every traffic call 403s and the rest of the pass still lands.";

/// What `--doctor` could learn about the database.
#[derive(Debug, Clone)]
pub struct DbProbe {
    /// Whether the file was there before this run opened it. Opening creates a
    /// missing one, so a check made afterwards always says yes, and an empty
    /// database at a mistyped path reads as a lost history.
    pub path_existed: bool,
    pub writable: bool,
    pub user_version: i64,
    pub counts: Vec<(String, i64)>,
    pub repos: Vec<RepoRow>,
}

impl DbProbe {
    fn tracked_count(&self) -> usize {
        self.repos.iter().filter(|r| r.tracked).count()
    }
}

/// Read schema version, per-table row counts, and the repo list from an
/// already-open database. `path_existed` is the caller's to observe, because
/// it has to be read before the database is opened.
pub async fn probe_db(db: &Db, path_existed: bool) -> Result<DbProbe, DbError> {
    db.call(move |conn| {
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        // `is_readonly` covers an immutable/readonly-opened file; a data
        // directory owned by another uid fails earlier, in `Db::open`.
        let writable = !conn.is_readonly(rusqlite::MAIN_DB)?;
        let mut counts = Vec::with_capacity(TABLES.len());
        for table in TABLES {
            // Table names come from the const above, never from input.
            let n: i64 =
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
            counts.push(((*table).to_string(), n));
        }
        let repos = queries::known_repos(conn)?;
        Ok(DbProbe {
            path_existed,
            writable,
            user_version,
            counts,
            repos,
        })
    })
    .await
}

/// Render the report and decide the verdict. `true` means everything the
/// doctor checked is healthy.
///
/// `gh` is `None` without a token, and otherwise what
/// [`GhClient::check_token`] found.
pub fn doctor_report(
    cfg: &Config,
    db: &Result<DbProbe, DbError>,
    gh: &Option<Result<Option<RateLimitInfo>, GhError>>,
    token: Option<&str>,
    source: TokenSource,
    schedule: &Schedule,
    schedule_source: ScheduleSource,
) -> (String, bool) {
    let mut out = String::new();
    out.push_str("watchpost doctor\n\n");

    out.push_str("config\n");
    out.push_str(&format!("  {}\n", cfg.redacted_summary()));
    // `redacted_summary` describes the environment; this line describes what
    // the process actually resolved, which on a wizard install is the token in
    // the database and not the one (absent) in the environment.
    out.push_str(&format!(
        "  token in use: {}\n\n",
        token_summary(token, source)
    ));

    // "why has it not collected" is the question this tool exists for, and the
    // schedule now has three possible owners. A rejected WATCHPOST_CRON still
    // counts as the environment's (it hides the settings form all the same),
    // but the schedule running is then the default and not what it asked for.
    let cron_rejected = matches!(
        schedule,
        Schedule::Cron(running) if cfg.cron_schedule.as_ref().is_some_and(|set| set != running)
    );
    out.push_str("schedule\n");
    out.push_str(&format!(
        "  {schedule} ({})\n\n",
        match schedule_source {
            ScheduleSource::Env if cron_rejected => {
                "default; WATCHPOST_CRON is not a valid six-field expression"
            }
            ScheduleSource::Env => "WATCHPOST_CRON",
            ScheduleSource::Database => "settings page",
            ScheduleSource::Default => "default",
        }
    ));

    out.push_str("database\n");
    let db_ok = match db {
        Ok(probe) => {
            out.push_str(&format!("  path: {}\n", cfg.db_path.display()));
            out.push_str(&format!(
                "  exists: {}  writable: {}\n",
                if probe.path_existed {
                    "yes"
                } else {
                    "no (created now)"
                },
                yes_no(probe.writable)
            ));
            out.push_str(&format!("  user_version: {}\n", probe.user_version));
            for (table, n) in &probe.counts {
                out.push_str(&format!("  rows {table}: {n}\n"));
            }
            out.push_str(&format!(
                "  tracked repos: {} of {} known\n",
                probe.tracked_count(),
                probe.repos.len()
            ));
            probe.writable
        }
        Err(e) => {
            out.push_str(&format!("  path: {}\n", cfg.db_path.display()));
            out.push_str(&format!("  FAILED: {e}\n"));
            out.push_str(
                "  hint: the process must be able to create and write the database file and its \
                 directory.\n  In Docker the data directory is bind-mounted — chown it to the \
                 container uid (see README).\n",
            );
            false
        }
    };
    out.push('\n');

    out.push_str("github\n");
    out.push_str(&format!("  api base: {}\n", cfg.github_api_base));
    let gh_ok = match gh {
        // An install with no token is not healthy — it collects nothing — but
        // it is also not broken, so the hint names the two ways to fix it
        // rather than describing a failure.
        None => {
            out.push_str("  no token configured\n");
            // The bind address is deliberately not interpolated here. In the
            // image it is 0.0.0.0, which is where the server listens and not
            // an address anybody can open — printing it as a URL would send
            // the reader somewhere that does not resolve.
            out.push_str(
                "  hint: open watchpost in a browser and paste a personal access token on the\n  \
                 /setup page, or set WATCHPOST_GITHUB_TOKEN in the environment.\n",
            );
            false
        }
        Some(Ok(budget)) => {
            match budget {
                Some(rl) => {
                    out.push_str(&format!(
                        "  rate limit (core): {} of {} remaining, resets {}\n",
                        rl.remaining,
                        rl.limit,
                        format_reset(rl.reset, cfg.timezone)
                    ));
                    if rl.remaining == 0 {
                        out.push_str(
                            "  note: quota exhausted; collection will back off until reset.\n",
                        );
                    }
                }
                None => out.push_str("  rate limit: not enabled on this server\n"),
            }
            out.push_str(
                "  token scopes are not readable over the API — if traffic calls 403, see the hint below.\n",
            );
            out.push_str(SCOPE_HINT);
            out.push('\n');
            true
        }
        Some(Err(e)) => {
            out.push_str(&format!("  FAILED: {e}\n"));
            if is_auth_error(e) {
                out.push_str(SCOPE_HINT);
                out.push('\n');
            } else {
                out.push_str(
                    "  hint: check network access to the API base above, and any proxy settings.\n",
                );
            }
            false
        }
    };
    out.push('\n');

    out.push_str("repos\n");
    match db {
        Ok(probe) if probe.repos.is_empty() => {
            out.push_str("  none known yet — the first collection run discovers them.\n");
        }
        Ok(probe) => {
            out.push_str(&format!(
                "  {:<32} {:<8} {:<22} {:<7} {:<22} {}\n",
                "name", "tracked", "last_synced_at", "errors", "backoff_until", "last_error"
            ));
            for r in &probe.repos {
                out.push_str(&format!(
                    "  {:<32} {:<8} {:<22} {:<7} {:<22} {}\n",
                    r.name,
                    yes_no(r.tracked),
                    r.last_synced_at.as_deref().unwrap_or("-"),
                    r.error_streak,
                    r.backoff_until.as_deref().unwrap_or("-"),
                    r.last_error.as_deref().map(truncate).unwrap_or_default(),
                ));
            }
        }
        Err(_) => out.push_str("  unavailable (database could not be read)\n"),
    }
    out.push('\n');

    let ok = db_ok && gh_ok;
    out.push_str(if ok {
        "verdict: ok\n"
    } else {
        "verdict: problems found (see FAILED above)\n"
    });

    (out, ok)
}

/// How the report names the token actually in use.
fn token_summary(token: Option<&str>, source: TokenSource) -> String {
    match (token, source) {
        (Some(t), TokenSource::Env) => {
            format!("…{} from WATCHPOST_GITHUB_TOKEN", token_last4(t))
        }
        (Some(t), _) => format!("…{} from the database", token_last4(t)),
        (None, _) => "none".to_string(),
    }
}

/// Open the database and query GitHub, print the report, and return the exit
/// code. Opens its own `Db` — `--doctor` never reaches the server path.
pub async fn run_doctor(cfg: &Config) -> ExitCode {
    // The database is opened before the token is resolved because it is where
    // a wizard-supplied token lives: a doctor run that only read the
    // environment would report "no token" on an install that has one and is
    // working.
    let path_existed = cfg.db_path.exists();
    let (stored, stored_interval, db_probe) = match Db::open(&cfg.db_path) {
        Ok(db) => {
            let stored = db
                .call(|c| queries::get_setting(c, queries::GITHUB_TOKEN_KEY))
                .await
                .unwrap_or(None);
            let interval = db
                .call(|c| queries::get_setting(c, queries::SYNC_INTERVAL_KEY))
                .await
                .unwrap_or(None);
            (stored, interval, probe_db(&db, path_existed).await)
        }
        Err(e) => (None, None, Err(e)),
    };
    let (token, source) = resolve_token(cfg.github_token.as_deref(), stored);
    let (schedule, schedule_source) =
        resolve_schedule(cfg.cron_schedule.as_deref(), stored_interval.as_deref());

    let gh_result = match token.as_deref() {
        Some(t) => Some(match GhClient::new(t, cfg.github_api_base.clone()) {
            Ok(gh) => gh.check_token().await,
            Err(e) => Err(e),
        }),
        None => None,
    };

    let (report, ok) = doctor_report(
        cfg,
        &db_probe,
        &gh_result,
        token.as_deref(),
        source,
        &schedule,
        schedule_source,
    );
    print!("{report}");

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// 401 (bad or expired token) and 403 (authenticated but missing a
/// permission) are both fixed by editing the PAT, so both get the hint.
fn is_auth_error(e: &GhError) -> bool {
    matches!(
        e,
        GhError::Forbidden { .. }
            | GhError::Status {
                status: 401 | 403,
                ..
            }
    )
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn truncate(s: &str) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= ERROR_CAP {
        return flat;
    }
    let head: String = flat.chars().take(ERROR_CAP).collect();
    format!("{head}…")
}

/// A rate-limit reset instant, in the zone the operator reads clocks in.
///
/// `%Z` names that zone, replacing the old literal `Z` suffix: the digits are
/// no longer UTC's, so a marker claiming they are would be a lie.
fn format_reset(epoch_secs: i64, tz: Tz) -> String {
    match chrono::DateTime::<chrono::Utc>::from_timestamp(epoch_secs, 0) {
        Some(t) => t
            .with_timezone(&tz)
            .format("%Y-%m-%d %H:%M:%S %Z")
            .to_string(),
        None => format!("unix {epoch_secs}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_caps_and_flattens() {
        assert_eq!(truncate("a\nb"), "a b");
        let long = "x".repeat(200);
        let out = truncate(&long);
        assert_eq!(out.chars().count(), ERROR_CAP + 1);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn auth_errors_are_recognised() {
        assert!(is_auth_error(&GhError::Forbidden {
            url: "u".to_string()
        }));
        assert!(is_auth_error(&GhError::Status {
            status: 401,
            url: "u".to_string()
        }));
        assert!(!is_auth_error(&GhError::NotFound {
            url: "u".to_string()
        }));
    }

    #[test]
    fn reset_formats_in_the_display_zone() {
        let epoch = chrono::DateTime::parse_from_rfc3339("2026-08-17T09:05:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(format_reset(epoch, Tz::UTC), "2026-08-17 09:05:00 UTC");
        assert_eq!(
            format_reset(epoch, Tz::Europe__Madrid),
            "2026-08-17 11:05:00 CEST"
        );
        assert_eq!(format_reset(0, Tz::UTC), "1970-01-01 00:00:00 UTC");
    }

    #[test]
    fn reset_falls_back_on_an_unrepresentable_epoch() {
        assert_eq!(
            format_reset(i64::MAX, Tz::UTC),
            format!("unix {}", i64::MAX)
        );
    }
}
