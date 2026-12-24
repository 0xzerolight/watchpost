# Architecture

## Stack

An axum server rendering [maud](https://maud.lambda.xyz) templates, with htmx for the interactive
bits (event editing, filters) and Chart.js for the charts. Everything the browser loads —
Chart.js, htmx, Pico CSS, the app's own CSS and JS — is vendored and embedded in the binary with
`include_bytes!`, so there is no CDN, no asset directory and no network fetch at page load. Storage
is SQLite through rusqlite in WAL mode, accessed from async code via a blocking pool so collection
never stalls request serving. The result is one static binary and one data directory: the SQLite
file, the WAL sidecars beside it, and whatever pre-migration backups it has taken.

| Layer | Choice |
| --- | --- |
| HTTP | axum 0.8 |
| Templates | maud 0.28 |
| Storage | rusqlite, bundled SQLite, WAL |
| GitHub client | reqwest 0.13, rustls |
| Scheduler | tokio-cron-scheduler 0.15 |
| CSS | Pico CSS 2.1.1 |
| Fragments | htmx 2.0.11 |
| Charts | Chart.js 4.6.3 |

`assets/vendor/MANIFEST.txt` records each vendored file's version, sha256, source URL and license.

## Collection

- The collector runs on whichever schedule resolves first: `WATCHPOST_CRON` (six-field cron, UTC),
  then the interval saved from the settings page (`5m`–`13d`, swapped into the running scheduler
  without a restart), then the default `0 5 * * * *` — hourly at five past. Plus once at startup,
  plus whenever you press **Sync now**.
- Per tracked repo it calls `repos/{name}`, `/pulls`, `/traffic/views`, `/traffic/clones`,
  `/traffic/popular/referrers`, `/traffic/popular/paths`, `/releases` and — once, on first sync —
  `/stargazers` to backfill star history.
- It also fetches the repo's public GHCR package page
  (`github.com/{owner}/{repo}/pkgs/container/{name}`) unauthenticated and reads the container pull
  count off it — no API exposes that number. A 404 means the repo ships no such package and is
  skipped; the package must be named after the repo for this to find it. With a GitHub Enterprise
  `WATCHPOST_GITHUB_API_BASE` this step is off, so github.com never sees those repos' names.
- A repo is its GitHub id; its name is only the address the calls use. When a renamed repo's old
  name goes to a new repo, discovery moves the history to the new name with the id, and a sync
  that finds another repo's id at the stored name writes nothing.
- A per-repo failure records `last_error` and an exponential `backoff_until` and the loop moves on;
  one broken repo does not cost the others their pass. Partial success still writes what it got.
- A failure that is not the repo's own aborts the whole cycle instead, because the remaining repos
  would only fail too: a rate-limit response, which also closes the rate gate until the limit ends;
  a rejected token (401); or a repo for which GitHub could not be reached at all. None of them
  counts towards a repo's backoff, so the next cycle tries every repo again. The last two leave
  `last_error` on the repos the cycle did not reach. Saving a new token clears every backoff, and a
  cycle still running on the old one ends at its next failure without recording it on a repo.
- Writes are day-keyed, NULL-safe, monotonic upserts. A repeated pass on the same UTC day overwrites
  rather than double-counts, so a manual sync is always safe.

## Storage rules

The schema is deliberately opinionated about what a missing number means:

- `NULL` is "not observed". `0` is "observed zero". They are not the same and the charts do not
  treat them the same.
- A daily row never sums the day's polls. Stars, forks, watchers, open issues and open PRs hold the
  day's last reading, because they can fall. Everything else holds the day's highest: views, clones,
  referrers, paths, asset downloads and container pulls. The exception is an asset uploaded again
  under its old name, whose lower count replaces the old one.
- Views and clones are that UTC day's own traffic. A referrer or path row is not: its count and its
  uniques are GitHub's rolling 14-day totals as read that day.
- Level columns (`repo_stats.stars`, `forks`, `watchers`, `issues` and `prs`,
  `release_assets.download_count`, `container_pulls.pull_count`) carry forward across gaps at render
  time. Rate columns (views, clones) do not.
- The charts switch in Settings (forks, watchers, open issues, open PRs) is a display choice. The
  collector never reads it, so a chart switched back on shows its whole history.
- A day's release-asset rows are that day's complete asset list: a `/releases` read either lists
  every asset or writes nothing, and a later read the same day removes the assets it no longer
  lists. `release_readings` records every day that was read, so an empty list is a zero rather
  than a day not observed; a repo that has never had an asset still shows no download figure. The
  download total is the newest such day's sum, so an asset GitHub stops listing, renamed
  or deleted, drops out rather than being carried forward on its own. Download growth is measured
  per asset instead: each adds what it gained since its own previous reading, so an asset or release
  that leaves lowers the total without counting as negative downloads. When the total fell inside
  the selected period, a note under the Downloads chart says how many downloads left with it: each
  day's total before, plus that day's gains, less its total after. A period's growth is the sum
  of its days' gains, and unknown when nothing was read in it. An asset uploaded since the
  repo's previous reading day adds its whole count, because it started from zero; any other first
  reading is a baseline. An asset's previous reading is the newest one under its name with the same
  upload time, so an asset renamed onto a name another one had is not measured against it. One
  over-count is accepted: an asset renamed away and back is measured from its last reading under
  the first name, so what it gained under the second counts twice. `release_assets.created_at` is
  GitHub's upload time, which a rename keeps and a re-upload changes. It is NULL on rows written
  before schema v5 until a sync stamps the asset's time onto them. Empty reads made before schema
  v6 were not recorded.
- `releases` is GitHub's current list of published releases, not a history: each `/releases` read
  replaces a repo's rows, so a deleted release leaves with the next sync. Drafts are never stored.
  The repo page merges these rows with `events` on every render (`src/timeline.rs`) and never copies
  them there, so nothing in the app can edit one. A release the user logged by hand, as an event of
  kind `release` or `pre-release` that links to the release, or names its tag within a day of its UTC
  publish day, is left out.
- Before any schema upgrade the database is copied through SQLite's backup API to
  `data/watchpost.v{schema}.{timestamp}.bak`, newest three kept. The upgrade then runs in one
  transaction, so one that fails leaves the database at its old version. A database written by a
  newer build is refused rather than opened.
- `watchpost --backup <path>` makes the same kind of copy on demand, at the schema version the
  database has. It migrates neither file, so it is safe beside a server of another version. See
  [SECURITY.md](SECURITY.md#backups) for restoring one.

## Reading the numbers

A few things about GitHub's numbers are worth knowing before you draw conclusions from them.

**The 14-day window.** GitHub's traffic API only returns the last 14 days, which is the reason this
app exists: it samples hourly and keeps every day it has seen, so history accumulates past the
window. Days before your first run are gone for good — GitHub will not backfill them.

**Uniques are never summed.** A unique visitor on Monday may be the same person on Tuesday, so
adding daily uniques would overcount. Wherever a range covers more than one day — a chart zoomed
out to weeks or months, or the all-time referrer and path tables — the uniques figure shown is the
peak value stored for any one day in that range, not a total. For a referrer or path that value is
itself a 14-day figure. Counts (non-unique views and clones) are summed, because those are events.

**All-time referrer and path views are rebuilt, not summed.** GitHub reports each referrer and path
as a rolling 14-day total, so two stored days mostly count the same views. The tables chain windows
that share no day: a row's total is its own count on top of the total from at least 15 days before
it, or the previous row's total where that is larger. The figure is never above the real traffic. It
falls short for the time before the first run, for days that went unread, and while a source was too
quiet for GitHub's top ten.

**The period selector is a zoom, not a query.** A repo page opens on its whole history and ships
every day of it to the browser, so switching to 7, 30, 90 days or a year is instant and offline;
the `?days=` in the address bar is only a starting zoom, and the referrer and path tables ignore it
entirely (they are always all-time). The analytics page works the same way, and its repo table
takes it one step further: every period's growth and views figure is rendered into the page at
once and all but one hidden, so switching periods moves the table with the chart at no request —
and the figures are still correct with JavaScript off, which the chart above them cannot manage.

**A portfolio total is the sum of what was observed, never a sum with zeroes in it.** The analytics
star curve adds each tracked repo's carried-forward daily level. A repo watchpost had not started
watching yet contributes nothing to the days before its first reading rather than a zero, so the
curve on those days is the other repos alone; the day that repo is first read is a genuine step up
in the total. The portfolio badges are the sum of the per-repo growth figures, so a repo's first
reading steps the curve up without counting as growth, and a badge always equals its Growth column
added up.

**N days of growth hold N days of movement.** The growth of a level (stars, forks, watchers, open
issues and PRs, container pulls) is its last value minus the last value before the window opened, so the
window's first day counts like the others and the figure agrees with the Recent changes feed. When
nothing was read before the window, the first value observed inside it is the base: not observed is
not zero, and a repo first seen halfway through reports the movement between two real readings
instead of its entire star count. "All" always starts from the first reading. Download growth is
the sum of each day's gains instead, under the storage rules above.

**Gaps mean "not observed".** If the app was down for a day, that day has no row, and rate metrics
(views, clones) render as a gap rather than as zero — an honest hole beats an invented zero.
Levels (stars, download counts, forks, open issues) carry the last known value forward across the
gap, because a total does not stop existing when nobody is watching.

**The two before-and-after comparisons treat gaps differently, on purpose.** The analytics table's
views change compares a period with the equal span just before it, so it is shown only when every
day of both windows was observed: a gap in either would make one sum cover fewer days than the
other. An event's impact line on a repo page compares views per *observed* day, because its
after-window is still filling and is shorter than its before-window by design, so a rate is the
only fair comparison and a gap shrinks the denominator instead. Both leave out today, which GitHub
is still counting. The Views figure beside the change does not: it is the last N days including
today, while its change compares the N complete days ending yesterday with the N days before them,
so the two are not read off the same days.

**Stars are backfilled once.** On first sync of a repo, watchpost walks the stargazers API to
reconstruct the star history from before it was installed. GitHub stops paginating that endpoint at
40,000 stars, so for larger repos only the first 40,000 stargazers — the oldest ones — can be
reconstructed. The replayed history stops there, at 40,000 stars, and the chart shows a step where
it meets the first real reading. That step also reads as stars gained on the day of the first sync,
in the Recent changes feed and in every growth figure whose period holds that day. Daily sampling
takes over from then on.

**Times display in `WATCHPOST_TZ`; days are UTC.** Timestamps you read — "last synced", the
`--doctor` rate-limit reset, and the day a new event defaults to — render in the zone you
configure, with that zone's abbreviation. Everything that groups by day does not: the collection
schedule (`WATCHPOST_CRON` or the saved interval alike), the dates stored in the database, and the
chart columns are all UTC, because GitHub returns traffic already summed per UTC day and those
buckets cannot be re-cut. A collection also runs at startup,
so restarting is a way to force a refresh.

## Diagnostics

```sh
docker compose exec watchpost watchpost --doctor
```

`--doctor` prints the effective configuration (the token as last-4 and length only, never the value)
and where that token came from, the database path, schema version and per-table row counts, the
current GitHub rate limit budget, and a per-repo table of last sync time, error streak, backoff and
last error. It exits non-zero if the database is unwritable, the API is unreachable, or no token has
been configured yet — which makes it usable as a post-deploy check.
