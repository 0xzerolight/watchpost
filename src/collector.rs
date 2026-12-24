//! The collector cycle: discover repos, sync each tracked repo in isolation,
//! recompute deltas, then spend a shared page budget on star backfill.
//!
//! Two isolation rules drive the whole module:
//!
//! 1. **A broken repo costs only itself.** Every per-repo failure is recorded
//!    on that repo's row (`last_error` + exponential `backoff_until`) and the
//!    loop moves on. A repo whose endpoints partially failed still gets the
//!    pieces that succeeded written.
//! 2. **A failure that is not the repo's costs no repo a backoff.** A rate
//!    limit, a rejected token and an unreachable GitHub fail every repo alike,
//!    so they abort the cycle instead of burning requests that will also fail
//!    ([`cycle_abort`]). A limit closes
//!    [`RateGate`](crate::ratelimit::RateGate) until it ends; the other two
//!    leave `last_error` on the repos not reached, and the next cycle tries
//!    them all again. Charging them to the repos would keep each one waiting
//!    for up to a day after the token or the network was back.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use tracing::{debug, info, warn};

use crate::db::queries;
use crate::errors::{AppError, DbError, GhError};
use crate::gh_client::{GhClient, GhRelease, GhStar};
use crate::ratelimit::repo_backoff;
use crate::state::{AppState, CycleAbort, SyncStatus, lock_recover};
use crate::types::{AssetSnapshot, PopularDay, Release, RepoRow, StatSnapshot, TrafficKind};

/// Trailing window recomputed for referrer/path deltas each cycle.
const DELTA_WINDOW_DAYS: u32 = 21;
/// Stargazer pages one cycle may fetch, shared across all repos.
const STAR_PAGE_BUDGET: u32 = 1000;
/// GitHub stops paginating stargazers past 40k stars (400 pages of 100).
const STAR_PAGE_CAP: u32 = 400;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CycleReport {
    pub repos_ok: u32,
    pub repos_failed: u32,
    /// Tracked repos passed over because they were in backoff.
    pub repos_skipped: u32,
    /// How many repos were tracked when the cycle read its list.
    pub repos_tracked: u32,
    /// Set when the cycle stopped early: a failure that hits every repo alike,
    /// or a repo list it could not read. A kind rather than a message, so the
    /// sync panel can render the deadline in the display zone and never sees a
    /// database error's text.
    pub aborted: Option<CycleAbort>,
}

/// Run a cycle unless one is already in flight, in which case this returns
/// `None` at once. Every caller — the startup run, the cron tick, the manual
/// trigger — goes through here, so two cycles never overlap *and* a tick that
/// lands mid-cycle is dropped rather than queued behind it (queueing would
/// just re-run the same collection minutes late).
pub async fn try_run_cycle(state: Arc<AppState>) -> Option<CycleReport> {
    let Ok(_cycle) = state.sync_guard.try_lock() else {
        debug!("a cycle is already running; skipping this one");
        return None;
    };
    Some(run_cycle(Arc::clone(&state)).await)
}

/// Run one full collection cycle. Never returns `Err`: every failure is
/// either recorded against a repo or reported in [`CycleReport::aborted`],
/// so a scheduler tick can't be killed by one bad response.
///
/// Unguarded — [`try_run_cycle`] owns [`AppState::sync_guard`]. Call this
/// directly only where cycles are already known to be serialized (tests).
pub async fn run_cycle(state: Arc<AppState>) -> CycleReport {
    // Nothing to collect from yet. Returning before the status is touched
    // keeps the dashboard's sync banner idle rather than showing a cycle that
    // did nothing.
    let Some(gh) = state.gh() else {
        debug!("no GitHub token configured; skipping this cycle");
        return CycleReport::default();
    };

    set_status(
        &state,
        SyncStatus::Running {
            started: Utc::now(),
        },
    );

    let mut report = CycleReport::default();
    let mut failed: Vec<(String, String)> = Vec::new();

    if let Some(until) = state.gate.blocked_until() {
        warn!(%until, "cycle skipped: globally rate limited");
        report.aborted = Some(CycleAbort::RateLimited { until });
        finish(&state, &report, failed);
        return report;
    }

    let discovery = discover(&state, &gh).await;

    let tracked = match state.db.call(|c| queries::tracked_repos(c)).await {
        Ok(repos) => repos,
        Err(e) => {
            // The detail stays here, in the log; the panel gets the category.
            warn!(error = %e, "cycle aborted: repo list unavailable");
            report.aborted = Some(CycleAbort::Failed);
            finish(&state, &report, failed);
            return report;
        }
    };
    report.repos_tracked = u32::try_from(tracked.len()).unwrap_or(u32::MAX);

    // Any other discovery failure falls through: the per-repo calls keep the
    // tracked repos going without a fresh list.
    if let Err(e) = &discovery
        && let Some(abort) = cycle_abort(e)
    {
        stop_syncing(&state, &gh, &mut report, e, abort, &tracked).await;
        finish(&state, &report, failed);
        return report;
    }

    let mut synced: Vec<i64> = Vec::new();
    for (i, repo) in tracked.iter().enumerate() {
        if in_backoff(repo) {
            info!(repo = %repo.name, "skipped: in backoff");
            report.repos_skipped += 1;
            continue;
        }
        // Read per repo, not once per cycle: a long cycle can cross midnight,
        // and the repos after the crossing belong on the new day.
        let today = Utc::now().format("%Y-%m-%d").to_string();
        match sync_one_repo(&state, &gh, repo, &today).await {
            Ok(None) => {
                let (id, now) = (repo.id, Utc::now().to_rfc3339());
                if let Err(e) = state
                    .db
                    .call(move |c| queries::record_sync_ok(c, id, &now))
                    .await
                {
                    warn!(repo = %repo.name, error = %e, "recording sync success failed");
                }
                report.repos_ok += 1;
                synced.push(repo.id);
            }
            Ok(Some(partial)) => {
                // Data landed, so the repo is healthy enough to retry next
                // cycle: no backoff, and the error streak is left where it is.
                // Only a total failure feeds the exponential backoff — a repo
                // with one permanently broken endpoint would otherwise walk its
                // streak to the 24h cap and take its first real failure there.
                record_partial(&state, repo, &partial).await;
                synced.push(repo.id);
                report.repos_failed += 1;
                failed.push((repo.name.clone(), partial));
            }
            Err(e) => {
                // Not this repo's failure: stop rather than blaming (and
                // backing off) it and every repo after it. A network error
                // counts only here, where it means no endpoint could be
                // reached; one that timed out alone is a partial sync.
                if let AppError::Gh(cause) = &e
                    && let Some(abort) = cycle_abort(cause).or_else(|| {
                        matches!(cause, GhError::Network(_)).then_some(CycleAbort::Unreachable)
                    })
                {
                    stop_syncing(&state, &gh, &mut report, cause, abort, &tracked[i..]).await;
                    break;
                }
                // `last_error` is rendered in a tooltip and in the sync
                // banner, so what is stored is the user-facing category; the
                // full error goes to the log on the line below.
                let msg = user_message(&e);
                let streak = u32::try_from(repo.error_streak).unwrap_or(0);
                let until = (Utc::now() + repo_backoff(streak)).to_rfc3339();
                let (id, stored) = (repo.id, msg.clone());
                let charged = charge(&state, &gh, e.to_string(), move |c| {
                    queries::record_sync_err(c, id, &stored, Some(&until))
                });
                if !charged.await {
                    report.aborted = Some(CycleAbort::TokenReplaced);
                    break;
                }
                warn!(repo = %repo.name, error = %e, "sync failed");
                report.repos_failed += 1;
                failed.push((repo.name.clone(), msg));
            }
        }
    }

    if let Err(e) = state
        .db
        .call(|c| queries::update_deltas_recent(c, DELTA_WINDOW_DAYS))
        .await
    {
        warn!(error = %e, "delta recompute failed");
    }

    // Whatever stopped the cycle would fail every backfill request too.
    if report.aborted.is_none()
        && let Err(e) = backfill_stars(&state, &synced).await
    {
        match cycle_abort(&e) {
            // No repo to note it on: this cycle's syncs are already done.
            Some(abort) => stop_cycle(&state, &mut report, &e, abort),
            None => warn!(error = %e, "star backfill failed"),
        }
    }

    info!(
        ok = report.repos_ok,
        failed = report.repos_failed,
        skipped = report.repos_skipped,
        aborted = report.aborted.is_some(),
        "cycle finished"
    );
    finish(&state, &report, failed);
    report
}

/// Refresh the repo list from `/user/repos`. On success, upsert every repo
/// (metadata only — the `tracked` flag is the user's, never ours) and hide
/// every known repo GitHub no longer lists, tracked or not: the picker would
/// otherwise go on offering a deleted one. On failure, change nothing: a 500
/// must never be read as "all your repos vanished". The per-repo meta call in
/// [`sync_one_repo`] keeps metadata fresh in the meantime. The error is
/// returned as well as logged, because a rate limit or a rejected token met
/// here ends the cycle.
///
/// A `200 []` (PAT rotated without repo scope) or a truncated page list that
/// drops every tracked repo would hide the whole tracked set at once. So an
/// empty list, or a list in which *all* tracked repos are missing, is treated
/// as untrustworthy and hides nothing, untracked repos included. Narrower
/// glitches are self-healing: [`queries::upsert_repo`] clears `hidden`, so a
/// repo the next listing does include comes straight back.
async fn discover(state: &AppState, gh: &GhClient) -> Result<(), GhError> {
    let discovered = match gh.user_repos().await {
        Ok(repos) => repos,
        Err(e) => {
            warn!(error = %e, "repo discovery failed; keeping the current repo list");
            return Err(e);
        }
    };
    if discovered.is_empty() {
        warn!("discovery returned an empty repo list; refusing to hide tracked repos");
        return Ok(());
    }
    let seen: HashSet<i64> = discovered.iter().map(|r| r.id).collect();
    let hidden = state
        .db
        .call(move |c| {
            // One transaction: a listing that fails to write halfway through
            // would otherwise leave the repo table holding part of it, with the
            // hide step decided against a set nobody ever saw whole.
            let tx = c.transaction()?;
            for repo in &discovered {
                queries::upsert_repo(&tx, repo)?;
            }
            let known = queries::known_repos(&tx)?;
            let mut tracked = known.iter().filter(|r| r.tracked).peekable();
            if tracked.peek().is_some() && tracked.all(|r| !seen.contains(&r.id)) {
                // Only the hiding is refused; the metadata the listing did
                // bring is still the freshest we have.
                tx.commit()?;
                return Ok(None);
            }
            let missing: Vec<i64> = known
                .iter()
                .filter(|r| !seen.contains(&r.id))
                .map(|r| r.id)
                .collect();
            queries::mark_hidden(&tx, &missing)?;
            tx.commit()?;
            Ok(Some(missing.len()))
        })
        .await;
    match hidden {
        Ok(Some(0)) => {}
        Ok(Some(n)) => info!(count = n, "repos no longer listed upstream; hidden"),
        Ok(None) => {
            warn!("discovery lists none of the tracked repos; refusing to hide any repo");
        }
        Err(e) => warn!(error = %e, "discovery write failed"),
    }
    Ok(())
}

/// Whether a new token was installed since the cycle took `gh`, logging `e` as
/// the old one's failure if so.
///
/// A cycle keeps the client it started with. Once that client is replaced, what
/// it is refused says nothing about the repos or the token in use now, so its
/// failure ends the cycle and is charged to neither.
fn token_replaced(state: &AppState, gh: &Arc<GhClient>, e: &dyn std::fmt::Display) -> bool {
    let replaced = state.gh().is_some_and(|now| !Arc::ptr_eq(&now, gh));
    if replaced {
        warn!(error = %e, "ending cycle: the token was replaced while it ran");
    }
    replaced
}

/// Run `write`, which records the failure `detail` on the repos it hit, unless
/// a new token has replaced `gh` ([`token_replaced`]). `false` means it was
/// replaced and nothing was written.
///
/// Asked inside the database call, where saving a token cannot come in between:
/// [`apply_token`](crate::routes::setup::apply_token) clears the backoffs and
/// installs its client within one call too. Asking before the call would let a
/// token saved while this one waits its turn inherit the old one's failure.
async fn charge(
    state: &Arc<AppState>,
    gh: &Arc<GhClient>,
    detail: String,
    write: impl FnOnce(&mut Connection) -> Result<(), DbError> + Send + 'static,
) -> bool {
    let (app, used) = (Arc::clone(state), Arc::clone(gh));
    let charged = state
        .db
        .call(move |c| {
            if token_replaced(&app, &used, &detail) {
                return Ok(false);
            }
            write(c)?;
            Ok(true)
        })
        .await;
    charged.unwrap_or_else(|e| {
        warn!(error = %e, "recording the sync failure failed");
        true
    })
}

/// Stop the cycle over a failure every repo would share.
///
/// Only a rate limit closes the gate: it names the moment requests work again.
/// A token or a network can be back at any time, so the next cycle just tries.
fn stop_cycle(state: &AppState, report: &mut CycleReport, e: &GhError, abort: CycleAbort) {
    warn!(error = %e, reason = ?abort, "aborting cycle");
    report.aborted = Some(abort);
    if let CycleAbort::RateLimited { until } = abort {
        state.gate.block_until(until);
    }
}

/// [`stop_cycle`] while repos are still waiting for their sync, unless the
/// failure was a replaced token's ([`charge`]).
///
/// `unsynced` are the tracked repos this cycle will now not reach, the one that
/// met the failure included. For anything but a rate limit each gets the reason
/// as its `last_error`, which is what the dashboard's failed-sync line counts;
/// without it a dead token would leave every page looking healthy. Repos in
/// backoff keep the error that put them there: this cycle would have passed
/// them over anyway.
async fn stop_syncing(
    state: &Arc<AppState>,
    gh: &Arc<GhClient>,
    report: &mut CycleReport,
    e: &GhError,
    abort: CycleAbort,
    unsynced: &[RepoRow],
) {
    let ids: Vec<i64> = match abort {
        CycleAbort::RateLimited { .. } => Vec::new(),
        _ => unsynced
            .iter()
            .filter(|r| !in_backoff(r))
            .map(|r| r.id)
            .collect(),
    };
    let msg = e.user_message();
    let charged = charge(state, gh, e.to_string(), move |c| {
        let tx = c.transaction()?;
        for id in ids {
            queries::record_sync_aborted(&tx, id, &msg)?;
        }
        tx.commit()?;
        Ok(())
    });
    if charged.await {
        stop_cycle(state, report, e, abort);
    } else {
        report.aborted = Some(CycleAbort::TokenReplaced);
    }
}

/// Fetch every endpoint for one repo, then write whatever came back.
///
/// * `Ok(None)` — everything succeeded.
/// * `Ok(Some(msg))` — some endpoints failed; the rest was written.
/// * `Err(_)` — nothing usable came back (or the write failed). A
///   [`GhError::Network`] here means that no endpoint could be reached.
async fn sync_one_repo(
    state: &AppState,
    gh: &GhClient,
    repo: &RepoRow,
    today: &str,
) -> Result<Option<String>, AppError> {
    let name = repo.name.as_str();
    let mut errs: Vec<(&'static str, GhError)> = Vec::new();
    let mut attempted = 0usize;

    // A rate limit or a rejected token is global, so it bubbles out at once
    // instead of being collected as one more per-endpoint failure.
    macro_rules! fetch {
        ($label:literal, $call:expr) => {{
            attempted += 1;
            match $call.await {
                Ok(v) => Some(v),
                Err(e) if cycle_abort(&e).is_some() => return Err(AppError::Gh(e)),
                Err(e) => {
                    errs.push(($label, e));
                    None
                }
            }
        }};
    }

    // Always per-repo: the discovery listing omits `subscribers_count`, so
    // this is the single source of the metadata snapshot.
    let meta = fetch!("meta", gh.repo(name));
    // Every call goes by name, so a name GitHub has given to another repo
    // answers for that repo. Writing it under this id would splice a stranger's
    // numbers into this history; the next discovery moves this row to its new
    // name instead.
    if let Some(m) = &meta
        && m.id != repo.id
    {
        return Err(AppError::Gh(GhError::NameReused {
            name: name.to_owned(),
            id: m.id,
        }));
    }
    let pulls = fetch!("pulls", gh.open_pull_count(name));
    let views = fetch!("views", gh.traffic_views(name));
    let clones = fetch!("clones", gh.traffic_clones(name));
    let referrers = fetch!("referrers", gh.traffic_referrers(name));
    let paths = fetch!("paths", gh.traffic_paths(name));
    let releases = fetch!("releases", gh.releases(name));

    // Nothing at all came back — the repo is gone, renamed, or unreadable. An
    // error GitHub answered with is reported ahead of a network one: it proves
    // GitHub was reached, so the failure is this repo's and not the network's.
    if errs.len() == attempted {
        let answered = errs
            .iter()
            .position(|(_, e)| !matches!(e, GhError::Network(_)));
        return Err(AppError::Gh(errs.swap_remove(answered.unwrap_or(0)).1));
    }

    // GHCR container pulls: supplementary, deliberately outside `attempted` —
    // a gone repo must still read as a total failure, and its package page
    // 404ing (a success here) must not soften that verdict. No gate check:
    // `GhcrClient` never returns a rate-limit variant.
    let mut ghcr_pulls: Option<i64> = None;
    if let Some(ghcr) = &state.ghcr {
        match ghcr.container_pulls(name).await {
            Ok(found) => ghcr_pulls = found,
            Err(e) => errs.push(("ghcr", e)),
        }
    }

    let stats = meta.as_ref().map(|m| {
        // `open_issues_count` counts PRs too. Without a PR count both derived
        // values are unknown — writing NULL keeps whatever an earlier sync
        // observed today (the upsert is NULL-safe).
        let prs = pulls.map(i64::from);
        StatSnapshot {
            stars: Some(m.stargazers_count),
            forks: Some(m.forks_count),
            watchers: m.subscribers_count,
            // Clamped: the two counts come from separate requests, so a PR
            // opened between them could otherwise show negative issues.
            issues: prs.map(|p| (m.open_issues_count - p).max(0)),
            prs,
        }
    });
    let view_days = views.map(|v| v.days);
    let clone_days = clones.map(|c| c.days);
    let referrer_rows: Option<Vec<PopularDay>> = referrers.map(|rows| {
        rows.into_iter()
            .map(|r| PopularDay {
                name: r.referrer,
                title: None,
                count: r.count,
                uniques: r.uniques,
            })
            .collect()
    });
    let path_rows: Option<Vec<PopularDay>> = paths.map(|rows| {
        rows.into_iter()
            .map(|p| PopularDay {
                name: p.path,
                title: p.title,
                count: p.count,
                uniques: p.uniques,
            })
            .collect()
    });
    let published: Option<Vec<Release>> = releases
        .as_ref()
        .map(|rows| rows.iter().filter_map(GhRelease::published).collect());
    let assets: Option<Vec<AssetSnapshot>> = releases.map(|rows| {
        rows.into_iter()
            .flat_map(|rel| {
                let tag = rel.tag_name;
                rel.assets.into_iter().map(move |a| AssetSnapshot {
                    release_tag: tag.clone(),
                    asset_name: a.name,
                    download_count: a.download_count,
                    created_at: a.created_at,
                })
            })
            .collect()
    });

    let repo_id = repo.id;
    let date = today.to_string();
    state
        .db
        .call(move |c| {
            // One transaction for the whole repo: the endpoints that answered
            // land together or not at all, so a write that dies partway never
            // leaves a day made of one repo's stats and another's traffic.
            let tx = c.transaction()?;
            if let Some(m) = &meta {
                queries::upsert_repo(&tx, m)?;
            }
            if let Some(s) = &stats {
                queries::upsert_stats(&tx, repo_id, &date, s)?;
            }
            if let Some(days) = &view_days {
                queries::upsert_traffic_days(&tx, repo_id, TrafficKind::Views, days)?;
            }
            if let Some(days) = &clone_days {
                queries::upsert_traffic_days(&tx, repo_id, TrafficKind::Clones, days)?;
            }
            if let Some(rows) = &referrer_rows {
                queries::upsert_referrers(&tx, repo_id, &date, rows)?;
            }
            if let Some(rows) = &path_rows {
                queries::upsert_paths(&tx, repo_id, &date, rows)?;
            }
            if let Some(rows) = &assets {
                queries::prune_release_assets(&tx, repo_id, &date, rows)?;
                queries::upsert_release_assets(&tx, repo_id, &date, rows)?;
            }
            if let Some(rows) = &published {
                queries::replace_releases(&tx, repo_id, rows)?;
            }
            if let Some(count) = ghcr_pulls {
                queries::upsert_container_pulls(&tx, repo_id, &date, count)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;

    if errs.is_empty() {
        return Ok(None);
    }
    // Two renderings of the same list: the log keeps every detail, the stored
    // message keeps only the endpoint labels and the error categories, because
    // it is shown in the UI.
    let full = join_errors(&errs, GhError::to_string);
    warn!(repo = %name, detail = %full, "partial sync");
    let detail = join_errors(&errs, GhError::user_message);
    Ok(Some(format!("partial: {detail}")))
}

fn join_errors(errs: &[(&'static str, GhError)], render: fn(&GhError) -> String) -> String {
    errs.iter()
        .map(|(label, e)| format!("{label}: {}", render(e)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The user-facing text for a failed sync. A db failure has no category worth
/// showing — the operator's log line is the only useful account of it.
fn user_message(e: &AppError) -> String {
    match e {
        AppError::Gh(gh) => gh.user_message(),
        _ => "Sync failed; the error was logged.".to_owned(),
    }
}

/// Backfill full star history for repos that have never had it, spending at
/// most [`STAR_PAGE_BUDGET`] stargazer pages across all of them. `synced` are
/// the repos this cycle has synced, and the only ones touched here.
pub async fn backfill_stars(state: &AppState, synced: &[i64]) -> Result<(), GhError> {
    backfill_stars_with_budget(state, STAR_PAGE_BUDGET, synced).await
}

/// [`backfill_stars`] with an explicit page budget (tests inject a small one).
///
/// Only a failure that ends the cycle ([`cycle_abort`]) returns `Err` — it
/// stops the whole backfill, since it applies to every repo. Any other failure
/// is logged and the next repo is tried. A repo truncated by the budget is
/// deliberately *not* marked synced: it restarts from page 1 next cycle, which
/// is idempotent because the star upsert keeps the larger value per day.
pub async fn backfill_stars_with_budget(
    state: &AppState,
    budget: u32,
    synced: &[i64],
) -> Result<(), GhError> {
    // Reached directly from the tests as well as from a cycle, so it resolves
    // the client itself rather than taking one: an unconfigured install has
    // nothing to backfill from and nothing to report about it.
    let Some(gh) = state.gh() else {
        return Ok(());
    };

    let repos = match state
        .db
        .call(|c| queries::repos_needing_star_backfill(c))
        .await
    {
        Ok(repos) => repos,
        Err(e) => {
            warn!(error = %e, "star backfill skipped: repo list unavailable");
            return Ok(());
        }
    };

    let mut remaining = budget;
    for repo in repos {
        // Only a repo this cycle has synced. This call goes by name, and only a
        // sync notices that GitHub has given the name to another repo
        // ([`GhError::NameReused`]); `stars_synced` would make the stranger's
        // history final. The rows alone cannot tell: a repo ticked in Settings
        // while the cycle ran looks new rather than unsynced, and one the cycle
        // skipped can be out of its backoff by now.
        if !synced.contains(&repo.id) {
            continue;
        }
        let mut running = 0i64;
        let mut page = 1u32;
        loop {
            if remaining == 0 {
                info!(repo = %repo.name, "star page budget spent; resuming next cycle");
                return Ok(());
            }
            if page > STAR_PAGE_CAP {
                warn!(
                    repo = %repo.name,
                    "stargazer pagination cap reached (GitHub serves only the first 40k); \
                     marking synced"
                );
                mark_synced(state, &repo).await;
                break;
            }

            let fetched = gh.stargazer_page(&repo.name, page).await;
            remaining -= 1;
            match fetched {
                Ok((stars, more)) => {
                    let days = cumulative_days(&stars, &mut running);
                    let id = repo.id;
                    if let Err(e) = state
                        .db
                        .call(move |c| queries::insert_star_history(c, id, &days))
                        .await
                    {
                        warn!(repo = %repo.name, error = %e, "star history write failed");
                        break;
                    }
                    if !more {
                        mark_synced(state, &repo).await;
                        break;
                    }
                    page += 1;
                }
                // GitHub's 40k cap surfaces as 422; the rest is unreachable
                // forever, so never re-attempt this repo.
                Err(GhError::Status { status: 422, .. }) => {
                    warn!(repo = %repo.name, "stargazer pagination capped (422); marking synced");
                    mark_synced(state, &repo).await;
                    break;
                }
                Err(e) if cycle_abort(&e).is_some() => {
                    // The syncs are all done, so the cycle has nothing to
                    // report; the next one goes on with the new token.
                    if token_replaced(state, &gh, &e) {
                        return Ok(());
                    }
                    return Err(e);
                }
                Err(e) => {
                    warn!(repo = %repo.name, error = %e, "star backfill failed; next repo");
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Cumulative star totals per UTC day. `running` carries across pages, so the
/// series is a running total from zero — which is what the first 40k
/// stargazers of an own repo give us.
fn cumulative_days(stars: &[GhStar], running: &mut i64) -> Vec<(String, i64)> {
    let mut days: Vec<(String, i64)> = Vec::new();
    for star in stars {
        *running += 1;
        let date = star
            .starred_at
            .split('T')
            .next()
            .unwrap_or(&star.starred_at)
            .to_string();
        match days.last_mut() {
            Some((last, total)) if *last == date => *total = *running,
            _ => days.push((date, *running)),
        }
    }
    days
}

async fn mark_synced(state: &AppState, repo: &RepoRow) {
    let id = repo.id;
    if let Err(e) = state
        .db
        .call(move |c| queries::mark_stars_synced(c, id))
        .await
    {
        warn!(repo = %repo.name, error = %e, "marking stars synced failed");
    }
}

async fn record_partial(state: &AppState, repo: &RepoRow, msg: &str) {
    let (id, msg_owned, now) = (repo.id, msg.to_string(), Utc::now().to_rfc3339());
    if let Err(e) = state
        .db
        .call(move |c| queries::record_sync_partial(c, id, &now, &msg_owned))
        .await
    {
        warn!(repo = %repo.name, error = %e, "recording partial sync failed");
    }
}

/// The deadline a rate-limit error implies, or `None` if it isn't one.
pub(crate) fn gate_deadline(e: &GhError) -> Option<DateTime<Utc>> {
    match e {
        GhError::PrimaryLimited { reset_at } => Some(*reset_at),
        GhError::SecondaryLimited { retry_after } => {
            let wait = Duration::from_std(*retry_after).unwrap_or_else(|_| Duration::hours(1));
            Some(Utc::now() + wait)
        }
        _ => None,
    }
}

/// Why `e` ends the whole cycle, or `None` when it is one repo's or one
/// endpoint's.
///
/// A single network error is deliberately `None`: one timed-out request is weak
/// evidence, so [`run_cycle`] waits for a repo none of whose endpoints answered.
fn cycle_abort(e: &GhError) -> Option<CycleAbort> {
    match e {
        GhError::Status { status: 401, .. } => Some(CycleAbort::TokenRejected),
        _ => gate_deadline(e).map(|until| CycleAbort::RateLimited { until }),
    }
}

fn in_backoff(repo: &RepoRow) -> bool {
    repo.backoff_until
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|until| until.with_timezone(&Utc) > Utc::now())
}

fn set_status(state: &AppState, status: SyncStatus) {
    *lock_recover(&state.sync) = status;
}

fn finish(state: &AppState, report: &CycleReport, failed: Vec<(String, String)>) {
    set_status(
        state,
        SyncStatus::Done {
            finished: Utc::now(),
            ok: report.repos_ok,
            failed,
            skipped: report.repos_skipped,
            tracked: report.repos_tracked,
            aborted: report.aborted,
        },
    );
}
