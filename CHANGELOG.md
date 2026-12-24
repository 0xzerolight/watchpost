# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.6.0] - 2026-12-24

### Added

- **GitHub releases mark themselves on the charts and in the events list.** Releases are the most
  common cause of a movement, and each one had to be typed in as an event although `/releases` was
  already read every cycle. Each sync now stores the published releases in a new `releases` table
  (schema v7), and the repo page merges them with the user's events when it renders, on the UTC day
  they were published, with their tag, name and link. They are not copied into `events`: a copy
  could be edited until it no longer matched GitHub, and would outlive a release deleted there.
  Drafts are never stored, and pre-releases get a kind of their own, `pre-release`, so nightly
  builds can be muted without hiding releases. A release already logged by hand is not shown twice:
  a release event that links to it counts on any day, and one that names its tag counts within a day
  either side, because the add form offers the reader's own day and GitHub's is UTC.

- **Forks, watchers, open issues and open PRs are charts on the repo page, and each can be switched
  off.** All four were sampled on every sync and exported, but no chart plotted them. They sit in a
  compact row under the main tiles, because nine equal tiles would bury the figures people come for.
  Settings has a checkbox per chart; a chart that is off leaves no tile, no panel and no series in
  the page. The switch is a display choice and the collector never reads it: a day that was not
  sampled cannot be fetched later, so a chart switched back on still has its whole history. The
  choice is stored as the list of hidden charts in the existing settings table, so there is no
  migration and a chart added later starts out shown. Open issues and open PRs are drawn in a
  neutral colour, because more of either is neither good nor bad.

- **`watchpost --backup <path>` copies the live database.** The history cannot be fetched from
  GitHub again, and copying the file by hand is unsafe while the WAL holds committed rows. The
  documented alternative needed the `sqlite3` tool, which the image does not contain. The command
  uses SQLite's backup API, so the copy is consistent while the app is writing. It never overwrites
  a file, creates the copy with mode 0600 because it can hold a saved token, deletes a copy that
  failed and exits non-zero. It migrates neither file, so it is safe beside a server of another
  version. `SECURITY.md` gains a restore guide.

- **A pinned install now pins the image.** `WATCHPOST_REF` chose the compose file, but that file
  always named the `latest` image, so an install pinned to a release still ran the newest build. The
  compose file now reads `WATCHPOST_VERSION` (default `latest`), and both installers save it in
  `.env` when `WATCHPOST_REF` is a release tag. It can also be given to the installer directly,
  which is the way to pin the image next to a commit SHA. A pin holds until it is changed or
  removed; the installers and `update.sh` say when one is in force. The saved value is the one that
  runs: compose would let a `WATCHPOST_VERSION` in the shell override it for one run, and the next
  plain `docker compose up -d` could then start an older image that refuses the upgraded database.
  So the installers clear the variable once they have read it, and `update.sh` stops without
  updating when it names another version than `.env`. The compose files up to v1.5.0 cannot be
  pinned this way. The installer warns instead of saving a new pin next to one, and says when an
  earlier pin has no effect; `update.sh` warns too, and an install that old needs the installer
  re-run once before it can be pinned.

- **The Downloads chart says when removed releases lowered its total.** The total is GitHub's own
  and drops when a release is removed, while growth counts only downloads gained, so a repo could
  read 2,754 downloads with "+3,364 in 1 year" beside a line with a cliff in it. Both figures were
  right and nothing said so. A muted line under the chart now gives the number of downloads that
  left with the removed files, in each period in which the total fell and in no other. It is worked
  out day by day, as the total before plus the day's gains less the total after, so, unless a file
  was renamed in the period, the opening level, the growth and the note add up to the figure on the
  tile.

- **CI checks the shell scripts and the JavaScript.** Nothing executed `assets/app.js` in a test, so
  summing uniques or plotting a gap as zero would have passed. A new `lint` job runs shellcheck,
  `node --check` and Node's built-in test runner over the pure functions behind the charts. It needs
  no npm package, and `make ci` still needs no Node.

### Changed

- **Minimum supported Rust version is 1.89.** The SQLite fix under Security ships only in rusqlite
  0.41, which declares Rust 1.89; rusqlite 0.40 has no patched release. Building from source now
  needs 1.89 or newer. The Docker image already builds on a newer toolchain and is unaffected. The
  CI MSRV job, the README badge and CONTRIBUTING.md moved with it.

- **A malformed `.env` is reported at startup.** A line that does not parse, such as an unquoted
  value with spaces, ended the loading of the file there, and the error was discarded: every later
  setting silently took its default. The example file's own `WATCHPOST_CRON` line did this once
  uncommented. watchpost now prints the file and the line number to stderr, says that the settings
  from there on were not loaded, and starts as before. The line itself is never printed, because it
  can hold the token. The example is quoted now. Refusing to start was rejected: every setting has a
  default, and a service that runs on them with a warning beats one that does not run.

- **Repositories deleted on GitHub leave the picker, tracked or not.** Discovery compared only the
  tracked repositories with GitHub's listing, so a deleted, transferred or no longer accessible one
  that nobody tracked was offered in Settings for good. Every known repository is compared now, and
  one that is listed again comes back by itself. A listing that is empty or misses every tracked
  repository is still not trusted and hides nothing.

- **`--doctor` says when it created the database.** Opening the database creates a missing file, and
  the check for the file came afterwards, so a mistyped `WATCHPOST_DB_PATH` read `exists: yes` over
  an empty database. It now reads `exists: no (created now)`. A `WATCHPOST_CRON` that is not a valid
  six-field expression is also named as such, where the report used to print the default schedule as
  if the variable had set it.

- **The analytics page no longer reads the whole download history to draw Recent changes.** The feed
  covers two weeks, but its download query ran over every asset reading ever stored while holding
  the one database connection, so every other page waited for it. With three repos, 240 release
  assets and two years of history it took about 12 seconds in a debug build and now takes about 0.1.
  It starts each repo at its last reading before the window and looks up an older one only for an
  asset missing from that reading. The figures are unchanged.

- **Repositories are listed alphabetically whatever their case.** The picker in Settings, the
  dashboard and the repo switcher used SQLite's default order, which puts every capital letter
  before every lower-case one, so `octo/Zeta` came before `octo/alpha`.

- **A release tag publishes only when it matches the version and passes the gate.** The publish
  workflow built an image from any `v*` tag, so a tag pushed before the version bump, or on a
  failing commit, would have shipped. It now compares the tag with `version` in `Cargo.toml` and
  runs `make ci` before building. `latest` was also moved by every tag; it now follows stable
  versions only, so a pre-release no longer reaches everyone who pulls. A backport tag still moves
  it.

- **N days of growth now hold N days of movement.** Growth was measured from the level at the end of
  the window's first day, so that day's own movement was dropped: 100 stars gained six days ago
  showed as ±0 in 7 days while Recent changes listed them. It is now measured from the last value
  before the window, on the repo page tiles, the Analytics badges and Growth column, and the caption
  on each repository card. With no reading before the window, the first one inside it is still the
  base, because "not observed" is not zero and a newly tracked repo's whole star count is not
  growth. Most figures move slightly.

- **The database schema is now v7, and the upgrade is one-way.** v6 adds `release_readings`, one row
  for each day a repo's releases were read, filled in from the days that already hold assets, and
  drops three indexes that no query used. v7 adds `releases` for the release markers. Both steps run
  in one transaction. The database is backed up before the upgrade as usual, and an older version
  refuses to open it afterwards.

- **The longest sync interval is 13 days, not 14.** GitHub keeps 14 days of traffic, so an interval
  of the same length left no slack: a sync that ran slightly late lost a day of views and clones. A
  stored interval above the new limit is treated like any other invalid one, with a warning in the
  log and the hourly default.

- **The events list opens on the newest ten events and the newest ten releases.** One shared limit
  let a run of patch releases push the user's own posts, the rows they come to edit, behind the
  toggle. The toggle now says how many more rows it shows and, when the list holds both, how many
  events and releases stay when it closes.

- **An event's impact line says when it overlaps a release.** In a repo that releases often nearly
  every event shares its week with one, and calling that "another event" would have hidden the few
  that overlap another post.

- **Today's bar on the Views and Clones charts is drawn lighter and marked "still counting".**
  GitHub is still adding to the current UTC day, but its bar looked like a finished one, so the
  chart seemed to end in a drop. It now uses the same fade as a partly observed week, and its
  tooltip heading says why. The week or month that holds today is treated the same way, on its last
  day too, and the text screen readers get for the chart says that the last count is still counting.
  A day with nothing observed yet stays a gap, and running totals such as stars and downloads are
  untouched.

- **Changes in open issues and open pull requests are no longer green or red.** More open issues is
  not good news and fewer is not bad news, but the shared badge coloured them like star growth. The
  Analytics totals, the Recent changes feed and the repository tiles now show them in the page's
  text colour through one neutral variant of the badge, and the sign carries the direction.

- **The portfolio chart on Analytics is labelled "Stars".** Four totals sit above it and nothing on
  screen said which one it plots.

- **"Switch repository" and "+ Add event" are 36px tall on touch screens.** Both are disclosures
  drawn as buttons, so the rule that enlarged the other toolbar controls did not reach them. With a
  mouse they are unchanged.

- **The `audit` job runs `cargo audit` directly.** The action behind it, `rustsec/audit-check`, is
  archived and declared end-of-life by its authors. The job keeps its name and still fails on
  vulnerabilities only, and it no longer needs write access to checks.

- **The documentation says container pull counts are off on GitHub Enterprise.** They are read from
  the public package page on github.com, which an Enterprise install never contacts, but the
  `WATCHPOST_GITHUB_API_BASE` row did not mention it.

- **The vendored browser libraries are up to date: Pico CSS 2.1.1, htmx 2.0.11 and Chart.js 4.6.3.**
  They had fallen behind upstream (2.0.6, 2.0.4 and 4.4.7), and nothing tracks them automatically.
  Chart.js stops one release short of the newest: 4.6.4 was published only hours before this update,
  too recently for a problem in it to have been noticed. Each library stays inside its major
  version, and pages and charts look the same. One behaviour changes with Chart.js: a chart's
  tooltip now closes when the pointer moves off the plot onto an axis or the legend, where it used
  to stay open on the last column. A tooltip opened from an event marker is unaffected.

- **CI checks the vendored files against their manifest.** `assets/vendor/MANIFEST.txt` recorded a
  sha256 for each file, but nothing compared them, so an edited or swapped library would have gone
  unnoticed. The `lint` job now fails when a hash does not match, a listed file is missing, or a
  file is not listed. `CONTRIBUTING.md` gives the full upgrade steps.

### Fixed

- **An expired token or a network outage no longer keeps repositories from syncing for hours.** Only
  a rate limit was recognised as a failure that is not the repository's own. A rejected token (401)
  and an unreachable GitHub were charged to every tracked repository, whose backoff grew to as much
  as a day, and Sync now skips a repository in backoff: after pasting a new token nothing synced,
  and the star, fork and download readings of those days were lost. Both now stop the cycle, as a
  rate limit does, and the sync panel names the cause. No repository's backoff grows, so the next
  cycle tries them all. The repositories the cycle did not reach still carry the reason, so the
  "failed their last sync" line appears as before. One timed-out request is not taken as an outage:
  the cycle stops only when no request for a repository got through.

- **Saving a new token ends every repository's backoff.** A repository refused under the old token,
  for a missing permission for example, can wait up to a day before its next try. The new token is
  the likely cure, so the next sync tries every repository. A sync already running on the old token
  stops at its next failure instead of putting repositories back into backoff or reporting the new
  token as rejected.

- **A rate limit met while listing repositories stops the cycle.** It was logged and ignored, so the
  cycle went on sending requests under the limit, and with nothing tracked the panel said "Nothing
  to sync yet" instead of naming the limit.

- **GitHub Enterprise Server works with rate limiting turned off.** Such a server answers
  `/rate_limit` with a 404, which was the only check a token had to pass, so the setup page rejected
  every valid token and `--doctor` failed a healthy install. On that answer watchpost now asks the
  authenticated `/user` instead. The 404 alone is not accepted, because a wrong
  `WATCHPOST_GITHUB_API_BASE` answers with one too.

- **A blank environment variable counts as unset.** `WATCHPOST_DB_PATH=` opened SQLite's private
  temporary database, which held all history and the saved token until the next restart discarded
  them. A blank `WATCHPOST_CRON` overrode the interval saved in Settings, a blank `WATCHPOST_LOG`
  hid every warning, and a blank port, timezone or API base stopped the start. Values are also
  trimmed now, as the token's already was.

- **The star backfill no longer writes another repository's history.** When a repository's old name
  has gone to a new one, its sync refuses to write, but the one-time star backfill later in the same
  cycle used the name without that check and marked the result final. The backfill now runs only for
  repositories the same cycle has synced. That also covers a repository ticked in Settings while a
  cycle was running, which used to go straight to the backfill: it now waits for the next cycle,
  which syncs it first.

- **A long secondary rate limit is not retried early.** A `retry-after` above two minutes was cut to
  two minutes and followed by a request GitHub had asked not to receive. The cycle now stops at once
  and waits for the full time.

- **All-time referrer and path views keep growing under steady traffic, so existing figures rise
  after this upgrade.** GitHub reports each referrer and path as a rolling 14-day total, and the
  tables added up that total's day-over-day increases. Under steady traffic the views leaving the
  window hide the ones arriving, so a source sending ten views a day stopped at 140 for good and one
  old spike outranked it. The figure is now rebuilt from the stored totals by chaining windows at
  least 15 days apart, which share no day. It never exceeds the real traffic. It still falls short
  for the time before the first run, for days that went unread, and while a source was too quiet for
  GitHub's top ten. Nothing is re-collected: the stored history gives the new figures on the first
  page load, and the order of the tables can change with them.

- **A popular path shows its current title.** A page renamed on GitHub kept whichever of its titles
  came last in the alphabet. The table now shows the newest one read.

- **The dashboard keeps showing stars, forks and issues when one GitHub request fails.** Cards,
  portfolio totals and the leaderboard read every figure from the newest stored day. If only traffic
  had answered that day, the star count read "—" beside a chart still drawing it, the portfolio
  total dropped, and the repo fell to the bottom of the leaderboard. Each figure now carries its own
  last known value, as the charts always have.

- **A repo's first release counts in its downloads badge.** Recent changes reported a new release's
  first-day downloads while the badge on the repo page showed ±0, because the badge measured growth
  from a level that already included that day. The badge now adds up each day's own gain, the number
  the feed shows. Two effects follow: a 7-day figure covers all seven days rather than the six steps
  between them, and a period in which no release data was read shows "—" instead of ±0.

- **Referrer and path deltas in the JSON export no longer compare unrelated fortnights.**
  `count_delta` and `uniques_delta` subtracted the previous reading even when it was more than two
  weeks older. The two counts then cover separate periods, and the result also changed as the row
  aged. A reading at least 14 days after the previous one now carries its whole count. Rows older
  than 21 days keep the delta they were stored with.

- **A failed upgrade no longer uses up the pre-upgrade backups.** Each schema step was committed on
  its own, so an upgrade that failed halfway left an intermediate version. Under `restart:
  unless-stopped` every retry backed that version up again until the only copy from before the
  upgrade was pruned. All steps now run in one transaction and a failure leaves the database at its
  old version. A backup that fails partway is deleted rather than kept as one of the three.

- **Plain HTTP keeps working after an HTTPS visit to the same hostname.** The CSRF cookie had one
  name for both schemes. A browser never lets a plain-HTTP response overwrite a `Secure` cookie, nor
  sends that cookie over plain HTTP, so one visit through a TLS proxy left every form and button on
  the plain-HTTP address answering 403 for the cookie's thirty days. The cookie is now
  `__Secure-wp_csrf` when `X-Forwarded-Proto` says HTTPS and `wp_csrf_http` otherwise, and each
  request is checked against its own scheme's name only. Accepting either name was rejected: over
  HTTPS it would honour a cookie planted from plain HTTP. Neither name is the old `wp_csrf`: a
  browser that visited an earlier version over HTTPS still holds that one as a `Secure` cookie,
  which plain HTTP can neither send nor replace, so keeping the name for plain HTTP would have left
  exactly the browsers already locked out as they were. A page left open during the upgrade gets one
  403 until it is reloaded.

- **Event dates must fall between 1970 and 9999.** A half-typed year such as `0026`, or one with
  five digits, was accepted and stored. The date column is ordered as text, so a five-digit or
  negative year sorted before every real date. Adding and editing an event now both refuse such a
  date with a message under the field.

- **A sorted table is no longer cached as the whole repo page.** `/repos/{id}` answers a table sort
  with just that table, at the page's own address, and `/settings` does the same for its repo list.
  The response did not say so, so a cache was free to show the bare table to someone opening the
  page. `Vary` now names `hx-target` beside `accept-encoding`, on every response, so a new fragment
  cannot forget it.

- **A repeated query key opens the default view.** `/repos/{id}?days=7&days=30`, and the same on
  `/analytics`, answered an unstyled plain-text 400, although any other unusable value already fell
  back to the default. A repeated key now does too.

- **The repository picker fills in by itself on a first run.** Saving a token starts the first
  discovery and opens Settings at once, so the picker was drawn before GitHub had answered and
  stayed empty until a reload, under a line asking the reader to load what was already loading. It
  now says the repositories are loading. The status poll that finds a sync finished sends an
  `HX-Trigger: wp-synced` header, and one listener in `app.js` fetches the picker again. The same
  refresh brings "Last synced", the error marks and an outdated save notice up to date after every
  sync. A picker that holds unsaved ticks, keyboard focus or a request in flight is left alone, and
  that is checked again when the answer arrives, so a box ticked in between is kept.

- **Saving the picker no longer untracks a repository it did not show.** An unticked box sends
  nothing, so the handlers read every repository missing from the form as cleared. A tracked
  repository that GitHub had stopped listing and that came back while the page was open was
  therefore untracked by the next save, and stopped being collected. The form now names the rows it
  showed, and only those can change. Both picker writes also run in one transaction.

- **A "session expired" message stays until it is read.** While a sync ran, the status poll cleared
  any error message within two seconds. The guard against that inspected the element that made the
  request, which the poll's own swap had already removed. It now asks whether the reader started the
  request, and a message a poll raised itself still clears when polling recovers.

- **A failed read no longer claims a change was lost.** A server error on a sort link or a poll said
  "your change was not saved", though there was no change. It now says the page could not be
  updated.

- **Settings keeps the keyboard where it was.** Saving the start page, the interval or the token
  with the keyboard dropped focus to the top of the page, because focus is restored by id and those
  buttons had none. A refused token on Settings is now marked and explained at its field, as on the
  setup page: both pages render one form where there were two copies that had drifted apart. The
  interval's format hint is tied to its field. A refusal that arrives after the reader has moved to
  another field leaves the caret there.

- **Settings confirmations and spinners are right for screenreaders.** "Saved." in three panels
  arrived with a live role inside a swap, which some screenreaders skip. It now goes through the
  page's one live region. Idle spinners no longer expose a permanent "Loading" beside every button.

- **"Next sync" shows minutes.** The countdown cut to whole hours, so an interval just saved as 6h
  was answered with "in 5h". It now reads "in 5h 59m".

- **The setup page says what needs JavaScript there.** Without JavaScript it spoke of charts and
  totals it does not have. It now says that saving the token needs JavaScript and names
  `WATCHPOST_GITHUB_TOKEN` as the alternative.

- **The y axis no longer repeats one label on every gridline.** Totals of 10,000 and over were
  always shortened to one decimal, but the stars, downloads and container pulls axes do not start at
  zero, so a move from 52,376 to 52,382 printed "52.4K" five times. The axis now shortens only when
  its step is wide enough for the short form to tell neighbouring lines apart, and prints the full
  figure otherwise. One format is used for the whole axis.

- **A repository with no stars gets an axis from zero.** Chart.js widens a range of one value by one
  in each direction, so an all-zero series was drawn on an axis from -1 to 1. No series here can be
  negative, so the axis minimum is held at zero.

- **Counts have thousands separators everywhere.** Tiles, cards and tables printed "1234567" while
  the tooltip printed "1,234,567" in the browser's own locale and the axis "1.2M". Every printed
  count now goes through one formatter in `ui.rs`, and the charts are fixed to the same separator.
  An unobserved figure is still a dash. Attributes, the JSON islands and the CSV export keep bare
  digits.

- **The 1-year view no longer calls days it cut off "not observed".** 365 days is not a whole number
  of weeks, so the first column usually starts mid-week, and its heading said "4 of 7 days observed"
  although the other three had been. It now says "4 of 7 days in this period" and mentions
  observation only when a day inside the period is really missing. The column is still drawn faded,
  because it sums fewer days than its neighbours.

- **An event on a Monday keeps its date in a weekly tooltip.** The tooltip left the date out when it
  matched the column's key, which is right for a one-day column, but a week's key is its Monday. The
  width of the column now decides.

- **On a touch screen, tapping a column with an event shows its figures.** A tap is the only way to
  open the tooltip there, and it also counted as the click that jumps to the events table, so the
  chart scrolled away before it could be read. On a touch pointer only the event's dot jumps now. A
  mouse click anywhere in the column still does.

- **Charts describe themselves to a screenreader.** The accessible name was a fixed "Stars over
  time". It now gives the period, the first and last observed values, the highest and when, and how
  many days, weeks or months were not observed, and it follows the period selector. Uniques are
  never totalled.

- **Back after sorting a table no longer leaves blank charts.** With htmx's history cache off, a
  miss made htmx fetch the page and swap its body in, and charts are built only when a page loads.
  `refreshOnHistoryMiss` turns that into a real page load.

- **Sparklines are no longer clipped at the top and bottom.** The highest and lowest runs sat on the
  canvas edge, which cut half the stroke off.

- **The kind filter no longer hides the event you are working on.** Adding an event of a muted kind
  said "Event added." above a list without it, and an edit refused by the server vanished with its
  error messages if its new kind was muted. Saving an event now brings its kind back into view and
  leaves the list open in case the event is one of the older ones, and the row being edited carries
  no kind for the filter to match. Skipping that row by its class in the script was rejected: htmx
  keeps the old row's class on the new one until after the filter has run.

- **Hiding every kind says so.** With all kinds muted the events table was a bare header, which
  reads as a repo with no events. It now says "The kind filter hides every event here. Press All to
  show them." Pressing All with nothing muted does nothing, where it used to expand the older
  events, and a repo without kinds has no filter row.

- **The event edit row labels its fields.** Title, Link and Notes were three unnamed boxes under one
  "Event" heading, and on a phone, where the headings are gone, none of the five fields had a
  visible name. The three labels now always show, and Date and Kind show theirs on a phone.

- **A refused event puts the cursor in the field that is wrong.** Focus went to the date or stayed
  on the button, whichever field had failed. It now goes to the first field with a message, unless
  you were already typing in one. Cancel returns to that row's Edit button instead of the whole
  section.

- **Analytics says what its figures cover.** The change under each portfolio total had no period,
  while the repo page writes "in 30 days"; both now do. When the recent changes list is cut at 20
  rows it says "Showing the 20 newest changes." It used to send readers to the repository pages for
  older ones, and those pages have no such list.

- **Traffic tables are readable on a phone.** The "Peak uniques" heading could not wrap, so two
  number columns took more than half the width and names broke mid-word. The heading wraps now and
  the names get the space.

- **Small layout fixes.** "+ Add event" stays where it is when it opens, so a second press closes
  it. "Show all" has the same thin border as the other buttons, the GitHub link matches the text
  beside it, and the metric tiles' captions line up at every period. Settings buttons no longer
  touch what is above or below them. On touch screens, the recent changes links, repository names,
  menus and toolbar buttons are taller.

- **`WATCHPOST_PORT` and `WATCHPOST_HOST` in `.env` no longer break the container.** Compose hands
  the whole `.env` to the container, so either value moved the app off the port the compose file
  maps, and the page did not load. Both compose files now set the container side to `0.0.0.0:8080`,
  which wins over `.env`. An existing install gets this when its compose file is next downloaded, by
  re-running the installer.

- **`WATCHPOST_HOST_PORT` works when building from source.** `compose.yml` hardcoded 8080, although
  the README and `.env.example` describe the variable as read by compose.

- **Re-running the installer keeps your port and your compose edits.** With `WATCHPOST_HOST_PORT`
  unset, a re-run wrote 8080 over the saved port, and the downloaded compose file replaced the
  existing one without a copy. The saved port is now read back from `.env`, and a compose file that
  differs is kept as `docker-compose.yml.bak`.

- **The installers no longer damage `.env`.** On Linux and macOS, a file without a final newline had
  `PUID=` glued onto its last value, which could be the token, and a file holding only the key being
  replaced ended the script without a message. On Windows, a file with exactly one other line had
  the port joined onto that line, because PowerShell unrolls a one-element array into a string.

- **The installers report failures as failures.** With Docker installed but stopped they blamed the
  image's visibility, because `docker compose version` succeeds without a daemon; they now check
  `docker info`. When the app never answered on `/health` they still printed "watchpost is running";
  they now stop, and the bash installer exits 1. On Windows an error no longer closes the PowerShell
  window before it can be read.

- **A cut-off download of `install.sh` or `update.sh` runs nothing.** Piped into bash, each
  statement ran as it arrived, so a dropped connection could leave half an install. The body is now
  a function called on the last line.

- **Boot autostart finds Docker outside `/usr/bin`.** The systemd user unit hardcoded
  `/usr/bin/docker`; the installer now writes the path it found. The unit's `After=` and `Wants=`
  lines named system units, which a user service cannot see, and are gone. Re-run with
  `WATCHPOST_AUTOSTART=yes` to rewrite an existing unit.

- **The container repairs wrong ownership inside `data/`.** Only the directory's own owner was
  checked, so a backup restored with `sudo cp` stayed root-owned and the container exited. Every
  entry is now checked and only the wrong ones change; one that cannot be changed, such as a
  read-only mount inside `data/`, is reported as a warning and the container still starts. A
  database relocated with `WATCHPOST_DB_PATH` no longer has its whole parent directory taken over,
  only the directory itself and the database's own files, and a path directly in `/` is refused.

- **The documented installer commands pass their variables.** `WATCHPOST_HOST_PORT=9000 curl … |
  bash` sets the variable for `curl` only, so the installer used 8080 and fetched the compose file
  from `main`. The variable now sits before `bash`.

- **An empty release list is now recorded as read.** A successful read that listed no files left
  nothing behind, so it looked like a day nobody read. After a repo's last release was deleted its
  downloads stayed in the total for good, and a repo's first release had no earlier reading to be
  newer than, so its first day of downloads could be lost. The total now falls to zero in the first
  case, and the first day counts in the second. A repo that has never published a file still shows
  no download figure at all, and empty reads made before this version cannot be recovered.

- **A release file renamed onto another file's old name no longer counts as new downloads.** A
  file's previous reading was looked up by name alone, so deleting `latest.apk` at 100 downloads and
  renaming `app-2.apk`, at 300, to `latest.apk` added 200 downloads nobody made to the badge and the
  feed. The earlier reading now counts only when its upload time matches or is unknown. A file
  renamed away and later back can still be over-counted, because files uploaded in the same second
  share an upload time and cannot be told apart across names.

- **A token saved while a sync is recording a failure no longer inherits it.** The collector checked
  whether the token had been replaced and then wrote the failure in a separate database call, and
  saving a token cleared the backoffs before it installed the new client. A save that landed in
  either gap left a repo waiting for up to a day on the old token's account. The check and the write
  now share one database call, and so do clearing the backoffs and installing the client.

- **Saving, adding or deleting an event asks before it discards other typing.** Each of these
  replaces the whole events section, so text typed into another open row or the add form was lost
  without a word. The page now asks first when another event form holds changes, and cancelling
  leaves everything as it was. Delete puts this in its existing question. A form the server refused
  counts as unsaved, because its text exists nowhere else. An editor that was only opened asks
  nothing.

- **Pressing Edit while a table sort is loading puts the cursor in the date field.** The page
  remembered one pressed control for all requests, so the sort's answer used up Edit's and moved
  focus to the events section. The control is now kept with its request, and an older answer leaves
  focus to the newer one.

- **Closing the events list under a kind filter no longer leaves a bare table header.** With every
  row of the closed list muted, closing it left column headings and nothing else. The check for an
  empty table looked only at the filter. It now also runs when the list opens or closes, and the row
  it shows says the filter hides every event there.

- **Hovering the marker lane describes the dot under the pointer.** Every column within eight pixels
  used to respond and the tooltip took the newest, which was the wrong one wherever dots sit close
  together.

- **A marker on the newest day is no longer cut in half.** On line charts, and on dense bar charts
  on a phone, the last column could sit a pixel or two from the edge of the chart, so an event or
  release dated today showed as a sliver. The axis now keeps room for a whole marker where there was
  none.

### Security

- **Private repository names no longer go to github.com from a GitHub Enterprise install.**
  Container pulls are read from the public package page on github.com, and that request was made
  whatever `WATCHPOST_GITHUB_API_BASE` said. An Enterprise install therefore sent its repository
  names to github.com every cycle, and stored the pull count of any public repository with the same
  name. The scrape and the repo page's GitHub link now exist only when the API base is
  `api.github.com`. Pull counts already stored are kept.

- **A token from `WATCHPOST_GITHUB_TOKEN` cannot be replaced from a browser.** SECURITY.md says the
  variable closes that path, and the pages offer no form, but `POST /settings/token` and `POST
  /setup` still accepted a token and used it until the next restart. Both now refuse before anything
  is sent or saved.

- **The database and its backups are readable only by the account that runs watchpost.** A token
  saved in the browser is stored in the database in plaintext, and the file was created with the
  system's default mode, normally readable by every account on the host. The database, its `-wal`
  and `-shm` files and each pre-migration backup now have mode 0600 on Unix. An existing database is
  tightened the next time it is opened; backups already on disk keep their mode. Another host
  account that reads the file directly, such as a backup job or a `sqlite3` shell, loses access and
  has to run as the owner or as root. Where the file system does not allow the change, watchpost
  logs a warning and starts anyway.

- **Only pages set the CSRF cookie.** Any response to a browser without the cookie carried a
  `Set-Cookie`, including assets, which are `public, immutable` for a year. A shared cache in front
  of watchpost that stored one with its cookie would have given every visitor the same token. The
  cookie now travels with HTML responses only; assets, exports and `/health` never set it.

- **Bundled SQLite 3.55.0 (rusqlite 0.44.0, libsqlite3-sys 0.41.0).** RUSTSEC-2026-0459
  (CVE-2026-119375): SQLite before 3.54.0 can return uninitialised page-cache memory in query
  results when it opens a database together with a `-wal` file whose page size differs from the
  database's. watchpost opens only its own database at `WATCHPOST_DB_PATH`, so it is exposed only
  when that file and its `-wal` were written by someone less trusted than the process, such as a
  database copied in from elsewhere. The daily relock workflow could not close this one: rusqlite
  0.40 requires `libsqlite3-sys ^0.38`, so `cargo update` cannot reach the patched 0.39, and its
  pull request failed the audit job. The bump is in `Cargo.toml` instead. rusqlite 0.41 makes the
  backup progress callback generic, so the pre-migration backup passes
  `rusqlite::backup::NO_PROGRESS` where it passed `None`. The same change moves quinn-udp 0.5.15 →
  0.5.16 (RUSTSEC-2026-0538), a receive loop a remote sender could keep spinning on Apple and some
  BSD targets. quinn-udp is reqwest's HTTP/3 transport and sits in the lockfile without being
  compiled into the binary.

- **url 2.5.9 and serde_json 1.0.157.** RUSTSEC-2026-0592: `Url::origin()` in url before 2.5.9
  overflows the stack on a deeply nested `blob:` URL. Three advisories cover serde_json 1.0.154:
  RUSTSEC-2026-0650, a crafted document that gets past the nesting limit and overflows the stack
  when parsed into a `Value`; RUSTSEC-2026-0649, a `RawValue` read from a `Map` without validation;
  and RUSTSEC-2026-0659, undefined behaviour on a map with `bool` keys. watchpost's own code calls
  none of these: it never asks for a URL's origin, and it reads GitHub's answers into its own types.

- **`SECURITY.md` states the DNS rebinding risk.** watchpost has no login and answers any `Host`, so
  a malicious page open in your browser can point its own domain at watchpost, read its data and
  submit its forms, even when the port is only on the loopback. The document now says so and names
  the mitigation: a reverse proxy that checks `Host` and is the only way in, or else staying on the
  loopback, which limits the exposure to browsers on that machine or at the far end of an SSH tunnel
  to it.

## [1.5.0] - 2026-11-02

### Added

- **Release asset upload times in the JSON export (`created_at`).** Each `release_assets` row
  carries GitHub's upload time for its asset, ISO 8601 UTC, and `schema_version` reads 5. It is
  `null` on a reading made before watchpost recorded the time, for an asset GitHub no longer lists:
  the first sync after the upgrade stamps it onto the earlier rows of every asset GitHub still
  lists. The time is recorded for the first-day download counting under Fixed; the CSV export,
  which is per-day chart data, is unchanged.

### Fixed

- **A repo keeps syncing after its old name goes to a new repo.** Renaming a repo and creating a
  new one under the old name stopped both discovery and that repo's sync. Every cycle and every
  repo refresh in Settings failed with `UNIQUE constraint failed: repos.name`. The listing gives the
  name to the new repo's id while the renamed repo's row still holds it, and the repo upsert
  resolved conflicts on the id alone, so the whole listing rolled back. The row never learned its
  new name, and its sync, which addresses GitHub by name, fetched the newcomer. The upsert now parks
  the stale row under `owner/name (id N)`, a name GitHub cannot issue because its names never
  contain a space. The renamed repo's own entry in the same listing then writes its real name, so
  the history stays with the id under the new name, and the new repo arrives untracked. Dropping
  `UNIQUE(name)` was the alternative, and it was rejected: it needs a table rebuild, and it would
  let two rows claim one name. That constraint was also all that stopped a sync at a reused name
  from writing the newcomer's traffic under the old id. A sync that gets a different id back from
  the stored name now writes nothing and reports that the name belongs to another repository; the
  next successful discovery moves the row to its new name.
- **Download growth no longer goes negative when a release leaves the repo.** The growth badges
  measured the download total's movement, and that total is GitHub's own sum, the figure a
  downloads badge shows. Moving a repo's resource releases to a separate repo, where the
  re-uploaded assets start again from zero, therefore took 1,608 downloads off the total, and every
  period that spanned the move showed its growth as −1,264 instead of the downloads actually
  gained. Growth now adds what each asset gained since its own previous reading, the arithmetic
  Recent changes uses. An older asset's first reading is its baseline rather than growth, so a
  renamed asset counts nothing, and an asset that leaves adds nothing. The total and its chart
  still follow GitHub and drop when a release leaves. Carrying a departed release's last sum in
  the total was the alternative, and it was tried and reverted: it set the total above the README
  badge.
- **Recent changes and the download growth badges count a new release's first day.** Both treated
  every asset's first reading as a baseline, because a name alone cannot tell a new upload from a
  renamed asset that arrives already holding its count. A day's row is that day's last reading, so
  a release published in the morning was first read with everything it collected until midnight,
  and that whole first day, usually its biggest, vanished from growth: a day that gained 16
  downloads, 11 of them on a release published that morning, showed +5. Schema v5 records GitHub's
  upload time for each asset (`release_assets.created_at`, also in the JSON export), and an asset
  uploaded since the repo's previous reading day now adds its whole count. A rename keeps its
  upload time and stays a baseline, and a same-name re-upload counts from zero instead of nothing.
  Counting only assets uploaded on the reading's own day was rejected: it misses an upload after
  the day's last reading, which on a daily schedule is nearly all of them. The first sync after
  the upgrade stamps the upload time onto the earlier rows of every asset GitHub still lists, so
  those releases' first days are recovered and growth figures rise once. The feed and the badges
  now read one query, and the feed no longer shows a re-upload as negative downloads. The cost
  that remains: an asset first listed more than a reading day after its upload, such as a draft
  the token cannot see, still counts its first reading as a baseline.

### Security

- **Security updates for bundled crates (rustls, pulldown-cmark).** Twelve RustSec advisories, each
  closed by a lockfile bump with no code change: rustls 0.23.45 → 0.23.46 (RUSTSEC-2026-0346 to
  0349), rustls-webpki 0.103.14 → 0.103.16 (RUSTSEC-2026-0382), webpki-root-certs 1.0.9 → 1.0.11
  (RUSTSEC-2026-0383), quinn-proto 0.11.16 → 0.11.19 (RUSTSEC-2026-0338 to 0342) and pulldown-cmark
  0.13.4 → 0.13.6 (RUSTSEC-2026-0433). One reaches watchpost, which speaks TLS only to the
  configured API base and the GHCR package page: rustls-webpki accepted chains through distrusted
  emSign intermediates, whose private keys are now public, wherever the system trust store allowed
  such a path, so an interceptor holding one of those keys could have posed as the API base and
  received the token. The rustls advisories need ECH, the `brotli` feature, a custom session store
  or post-quantum key exchange preferred over X25519, and the reqwest configuration here enables
  none of them. pulldown-cmark renders event notes on the repo page, and its advisory, quadratic
  parsing of nested image wikilinks, needs `ENABLE_WIKILINKS`, which watchpost leaves off.
  quinn-proto, reqwest's HTTP/3 transport, and webpki-root-certs, a root list used only on wasm32,
  sit in the lockfile but are not compiled into the binary. Every new version resolves under the
  1.88 MSRV. Most RustSec advisories never reach Dependabot, so a daily workflow now audits the
  lock and opens the relock as a pull request that merges itself once main's required checks pass;
  Dependabot keeps the crates, the Docker base images and the workflow actions current alongside
  it, merged the same way.

## [1.4.0] - 2026-10-02

### Added

- **Event impact lines (repo page, Events).** Each event row carries one muted line under its title
  comparing views per day over the seven complete UTC days before the event with the days from the
  event to yesterday, plus the star change over each window: `Views/day 38 → 89 (+134%) · stars ±0
  → +6 (2 days so far)`. Whether a post moved anything is the question the event log exists to
  answer, and until now the reader had to hover the chart either side of a marker and do the
  division by eye.

  It is a rate per *observed* day rather than a sum, because the after-window is still filling and
  is shorter than the before-window by design; a gap shrinks the denominator instead of counting as
  a zero day. Today's partial bucket is left out of both windows, uniques are not used because they
  cannot be summed, and the line is omitted when either window has fewer than two observed days.
  The percentage is worked out from the two rounded rates printed beside it, so the line never
  contradicts itself — computing it from the unrounded rates printed `2 → 2 (+43%)` on real data —
  and it is shown only when the before-rate is at least three views a day, below which a percentage
  is noise. Another event inside either window is flagged `(overlaps another event)` rather than
  hidden: the reader can judge an overlap, the code cannot. The series are the dense ones the page
  already loads, and an add, edit or delete swap reads them over the page's own window, so a
  re-rendered row agrees with the one the page load drew.

- **Views change against the previous period (Analytics).** The repo table's Views cell carries a
  signed percentage: the last N complete UTC days against the N days before them. Unlike the impact
  line it compares two equal spans, so it needs every day of both windows observed and an earlier
  sum above zero — a gap would make one sum cover fewer days than the other — and otherwise renders
  nothing, never `NaN%` or `Infinity%`. All has no previous period and no figure. Every period's
  value ships behind the hidden-span pattern, so a period change costs no request and the page is
  right with JavaScript off. "Reading the numbers" in ARCHITECTURE.md now says why the two
  comparisons treat gaps differently, and why the Views figure, which includes today, and its
  change, which does not, are not read off the same days. It is the leaderboard rather than a KPI
  tile because the leaderboard is where repos are compared.

- **Repository switcher and previous/next links (repo page).** The header gains a crumb back to
  Repositories, a Switch repository menu listing every tracked repo with the current one marked,
  Previous and Next in name order, a GitHub link, and the ⚠ sync-failure glyph beside the name when
  the last sync failed. Moving from one repo to the next used to mean a trip back through the
  dashboard. The list is the dashboard's own `repo_overview` read, made inside the page's existing
  `Db::call`, so the page still renders from one call and no query was added. On a repo page the
  Repositories nav entry is marked as the current section (`aria-current="true"`, a section rather
  than a page).

- **Sync failures on Repositories and Analytics.** When any tracked repo's last sync failed, both
  overview pages open with one line — "1 repository failed its last sync — see Settings" — linking
  to the picker, and the repo's card or leaderboard row carries the ⚠ glyph with the stored error
  category. Failures were visible only in the Settings picker, which is not where anyone looks day
  to day. The data was already in each page's `Db::call`, and only the category reaches the page.

- **Period carried in links between pages.** A non-default period now travels as `?days=N` in the
  repo header's crumb, switcher and previous/next links, in the Analytics leaderboard and Recent
  changes rows, and in the nav's Analytics link on a repo page; All removes it. Choosing 30 days on
  Analytics and opening a repo used to land on its whole history. The hrefs are rewritten in the
  browser on load and on every period change, by the same rule as the address bar, so with
  JavaScript off they are plain links. Remembering the period across visits was left out: a stored
  period changes what every page opens on, which makes it an implicit preference.

- **Share bars behind traffic-source names (repo page).** Each referrer and path name cell is shaded
  in proportion to its views against the largest row shown. The width is one of 21 `wp-share-N`
  classes in 5% steps rather than an inline style, which the CSP forbids, and the bar is CSS alone,
  so it survives a sort swap and works with JavaScript off. The number stays the accessible value;
  the bar is decoration.

- **A notice when JavaScript is off.** Every page opens its content with a `<noscript>` notice:
  charts and editing need JavaScript, and the tables and totals are complete without it. Before, a
  reader with scripts blocked saw empty chart space and dead buttons with no reason given. A
  `noscript` element is not a script, so the CSP is unaffected.

### Changed

- **Traffic sources as two side-by-side tables (repo page).** The Views section was two full-width
  20-row tables that took most of the page. It is now Traffic sources: Referrers and Paths side by
  side from 64rem and stacked below it, ten rows each, with a Show all button for the rest. A muted
  line says what the tables cover — "All time since Aug 2, not affected by the period above.
  Uniques is a peak, never a total." Both were true before and stated nowhere, and the period
  selector just above made the tables look filtered. The column is headed Peak uniques for the same
  reason. Paths display relative to the repo, with the full path in the cell's title, and GitHub's
  page title shows only when it says something the path does not. Name sorting ignores case.

  Every row is still server-rendered. The collapse is a class JavaScript applies, so with
  JavaScript off every row shows, and the expanded state survives a sort swap. The date in the line
  is the first observed views day in the payload the page already ships, so there is no new query.

- **A shorter events list (repo page).** Event rows are one line each — Date, Kind, Event, Actions —
  with notes behind a disclosure under the title instead of a column of their own. Edit and Delete
  are quiet outlined buttons, Delete in danger ink, each with a visually hidden name such as "Edit
  r/ajatt, 2026-09-01" so a screen reader knows which row it acts on. Only the newest ten events
  show, with "Show N older events" for the rest. Pressing a kind chip expands the list first, so a
  filtered view is never partial; editing an older event keeps it in view; a click on a chart column
  opens the list before scrolling to the row. The collapse is a class rather than `hidden`, because
  the kind filter already owns `hidden`. `#events-data` and the chart markers keep the full list.

  Below 40rem each row is a small grid — date, kind and actions, then the title, then the notes —
  and the edit row follows the same grid, so editing on a phone never scrolls sideways.

- **Compact event form with confirmations (repo page).** "+ Add event" is a compact button on the
  chip row, and the open form puts Date, Title and Kind on one row. The form is `novalidate`, so
  every rejection comes from the server's one validation path and renders like the edit row's,
  rather than a browser bubble for some fields and a server message for others. An empty date says
  "Pick a date.", and kinds are capped at 40 characters with a matching `maxlength`. Add, save and
  delete each confirm with one line ("Event added.") that a screen reader hears once.

  Delete's dialog names the event — `Delete “r/ajatt” (2026-09-01)? This cannot be undone.` — with a
  danger-styled Delete button. Any `hx-confirm` trigger can now set the dialog's heading, button
  label and danger style through `data-confirm-title`, `data-confirm-label` and
  `data-confirm-danger`; a trigger without them gets the plain Confirm dialog as before. The form
  also carries `method="post"` and an action, so a submit with JavaScript off is a POST the CSRF
  check refuses with the styled page, never a GET that drops the entry.

- **KPI tile captions (repo page).** Every tile says what its figure covers: "+18 in 30 days" on a
  level tile, "in 30 days" on a rate tile, and "since Feb 12" at All, the first observed day being
  where an all-time figure honestly starts. A series with no observation gets no caption, never
  "+0". The captions ship per period in hidden spans, like the deltas, so they are right with
  JavaScript off and a period change writes no text. Below 40rem the tiles sit two to a row, and an
  odd last tile spans it.

- **One chart tooltip for figures and events.** Hovering a column shows its values and, under a
  hairline, the events in that bucket with their kind chips. A column with an event used to show the
  marker's own tip instead of the numbers, so the two things a reader wants side by side were never
  on screen together. Event markers sit in a lane of their own above the plot, clear of the top
  gridline and the line itself, and only that lane hit-tests as a marker. A click on a column with
  events still jumps to the event row, and the tooltip lists series in legend order.

  A week or month bucket that was only partly observed says so in its title — "Week of 2026-07-27 ·
  1 of 7 days observed" — and draws its bar faded. A sparse week summed into one bar otherwise reads
  as a quiet week. Every plotted value and the day zoom are unchanged.

- **One accent colour for every chart series.** Stars, views, clones, downloads and container pulls
  all draw in one blue with its gradient wash; the uniques line under views and clones is muted ink
  and thinner, and the legend tells the two apart. The per-metric hues were borrowed event-kind
  slots, so a Downloads line could share its red with reddit's markers, and red and green belong to
  delta direction. Event kinds now skip the accent's slot: a kind whose hash lands on slot 0
  (youtube, twitter, launch) is moved to one of the other seven, in the server's chip and the
  client's marker alike, so no dot or chip reads as part of the series. Only those kinds change
  colour. Hashing every kind over seven slots would have recoloured most existing badges, and a
  ninth colour would sit next to one of the eight already spread round the colour wheel.

- **Recent changes grouped by day (Analytics).** The heading reads "Recent changes · last 14 days",
  each UTC day appears once as a small label above its rows, and each repo's deltas sit right after
  its name instead of pushed to the far edge. The list keeps 20 rows, and when there were more a
  closing line says older changes are on each repository's page, rather than the list stopping
  without saying so. The labels are the stored UTC dates and are never relabelled "Today", which
  would be wrong for a reader east or west of UTC for part of every day.

- **Leaderboard columns labelled by period (Analytics).** The Growth and Views headers say which
  period they follow ("Growth · 30 days", "· all time" at All), and Downloads and Container pulls say
  "total", because those two ignore the period. The table fits all six columns at 768px, and below
  40rem the name column stays pinned while the figures scroll. Zero growth reads "±0", like the tile
  badges, through the one signed-number formatter the tiles, the leaderboard, the feed, the cards and
  the impact line now share.

- **Dashboard cards (Repositories).** Footers line up across a row, a hairline replaces Pico's
  shadow, and the whole card opens the repo, with the ⚠ glyph and the last-synced time raised above
  the stretched link so their tooltips still show. A card carries its star growth ("+18 stars · 30
  days") when growth was observed, a lone reading draws a dot instead of an invisible sparkline, and
  "0 events" is left out. A repo that has never synced shows "Waiting for first sync · in 42m"
  instead of an empty sparkline over dashes that read as zeroes.

- **First-run guidance from setup to the first sync.** With nothing tracked, Repositories and
  Analytics say why — "No repositories tracked yet — watchpost only collects the ones you pick." —
  and link straight to the picker. Setup says it is step one of two and, on a valid token, goes to
  the picker rather than to an empty dashboard. Saving the picker says what happens next: "Saved —
  tracking 6 repositories. New ones fill in on the next sync (in 42m), or press Sync now above."
  Starting a sync on Save was left out: it brings GitHub calls forward from the schedule.

- **Repository picker order and layout (Settings).** Tracked repos list first, and the rest sit in a
  collapsed "Not tracked (N)" group inside the same form, so a Save still submits them. The table
  fits a phone, the ⚠ glyph and the fork and archived tags sit after the name, an untracked row
  leaves Last synced blank rather than saying "never", and Save sits under the table beside a "14 of
  26 tracked" count. With no repos loaded, only Refresh from GitHub shows.

- **Settings and setup layout and wording.** Settings is one centred column with inputs capped at a
  readable width. The three save buttons say what they save — Save start page, Save interval, Save
  selection — and the copy keeps one vocabulary: "repositories" in sentences, "track" as the verb,
  every notice a full sentence. The setup page shows the brand without nav links, which could only
  ever redirect back to it.

- **Current section marked in the nav.** The current nav item is ink, bold and underlined, and the
  brand is ink rather than link blue. Before, every nav link looked the same on every page.

- **One type scale, section rhythm and table style.** `h2` is 1.25rem at weight 600, clearly below
  the 2rem `h1`; sections sit one 2rem gap apart; small text has one size. Every data table shares
  one numeric style — right-aligned tabular figures, names that wrap, sort links in ink — and a
  table wider than its wrapper shows a scroll-edge shadow on the cut-off side. The period select
  matches the height of the buttons beside it, and the Analytics portfolio chart drops its card frame
  to match the repo page's chart. On a touch screen sort links, chips, disclosures and row actions
  get larger hit areas; with a mouse the look is unchanged.

### Fixed

- **Release downloads count a renamed asset once.** The download total carried every
  `(release_tag, asset_name)` pair forward on its own, on the reasoning that an asset with no row on
  a given day had simply not been re-read. That never happens: `/releases` is paginated
  all-or-nothing and the collector writes every asset of every release whenever it answers, so a
  pair missing from a later day is one GitHub no longer lists. GitHub keeps an asset's count across
  a rename, which meant a renamed asset was counted once under each name, and a deleted asset
  stayed in the total for good. One repo read 156 where GitHub and its downloads badge said 139,
  the difference being two APKs renamed after upload. The total and the chart now sum the newest
  day's rows and carry that day total across days with no read. A deleted asset therefore leaves the
  total, as it does on GitHub. Keying rows by GitHub's asset id was the alternative: it survives a
  rename, but it still keeps deleted assets, needs a migration, and has no ids for the rows already
  written.

  The same double count happened within a single day. The rename landed between two polls, and the
  day-keyed upsert only ever adds or raises rows, so the day kept the asset under both names and the
  total stayed doubled until the next day's read. Each successful read now also deletes that day's
  rows for assets it no longer lists, which makes a day's rows its last reading, as the storage
  rules already said. The rows written before this release keep that day's double count, which
  shows as a one-day spike on the chart. A read that answers with no assets at all leaves the
  day empty, so the previous day's total carries. That only happens when every asset has been
  deleted.

- **Portfolio badges no longer count a newly tracked repo as growth (Analytics).** The badges took
  the period's movement of the summed star curve, and that curve steps up by a repo's whole level
  on the day watchpost first reads it. Tracking a 400-star repo therefore showed as +400 stars of
  growth, and the badge disagreed with the Growth column beneath it. Each badge is now the
  None-aware sum of the per-repo growth figures, which already measure from a repo's first observed
  value inside the window, so a badge equals its column added up. The curve keeps its documented
  step.

- **The sync panel no longer reports a skipped or rate-limited cycle as a success (Settings).** A
  cycle with every repo in backoff, or with nothing tracked, read as a green "Synced 0 repos", and a
  rate-limited cycle as a green success for however many repos it reached first. The status now carries how many repos were skipped and
  whether the cycle stopped on the rate limit or failed, set by the collector where it happens
  rather than parsed back out of the cycle report's strings. Each case gets its own line: "Synced 4
  repositories · 2m ago"; "GitHub rate limit reached — sync stopped after 2 of 6. Resumes in 38m";
  a muted "2 skipped after recent errors; retried after their backoff"; "Nothing to sync yet — pick
  repositories below."; and, when every repo came back partial, "No repository fully synced", since
  partial reads have already written rows. A failed cycle shows a fixed category and no detail.

- **A rejected setup token no longer nests a second page inside the form.** The error branch
  answered with the whole setup page, which htmx swapped into the form, so a bad token showed a
  second nav and heading inside the first. It now answers with the form alone, the notice above the
  field, the field marked invalid and described by the notice, and focus back in it. Every setup and
  settings form also carries `method="post"` and an action matching its `hx-post`, so a submit
  before htmx loads is a POST and a token never lands in the address bar.

- **Unknown addresses and malformed ids show the styled Not found page.** An unknown path answered
  an empty 404 and a wrong method a bare 405, and `/repos/abc` answered axum's plain-text "Cannot
  parse `abc` to a `i64`". Every one of them now renders the app's own page, inside the setup gate,
  CSRF check and security headers, and never echoes the path, the method or the parser's message. A
  4xx page is a calm status notice; a 5xx keeps its alert.

- **Pages no longer scroll sideways on a phone.** Long repo names break after the owner's slash, the
  nav wraps at 360px and 320px, an edit row's hidden labels are clipped by the table wrapper rather
  than widening the page, a long kind chip stops at its cell, and the toast keeps equal gutters.
  Wide tables scroll inside their own wrapper, never the page.

- **Muted text, deltas and borders meet AA contrast in both themes.** Delta figures used the chart
  mark colours, which reach 3:1 — enough for a mark, not for text — and now read Pico's text-grade
  insert and delete colours. Muted text in the dark theme is lifted to 4.5:1 on the card surface, a
  dark chart slot that was byte-identical to its light twin is re-stepped, and tooltips, toasts and
  the skip link share one border token defined in both themes.

- **Keyboard focus and chip state show without colour or hover.** Every focusable control draws one
  opaque 2px ring set off from its edge, which Pico's translucent ring did not reliably show; a
  focused KPI tile differs from an unfocused one, and the tiles no longer draw one group ring
  around the whole row. A switched-off kind chip shows a hollow dot and a muted label, so on and off
  differ in shape and not only in colour, and unchecked checkboxes have a border that reads.

- **Swapped confirmations are announced once.** A status that arrives together with its text in an
  htmx swap is not reliably spoken, and a poll that re-renders unchanged text can be spoken again.
  Every page now has one visually hidden live region outside `<main>`, and a settle hook copies the
  first `data-announce` text of a swap into it only when it changed; the event confirmations and the
  sync sentence use it. When the control that started a swap is gone afterwards, focus lands on the
  nearest focusable container, such as the sync panel, rather than on `<body>`.

### Security

- **rustls 0.23.45, past RUSTSEC-2026-0285.** The TLS stack under every GitHub API call accepted
  TLS 1.3 handshake messages across encryption-level boundaries; 0.23.45 rejects them. watchpost
  only speaks TLS to the configured API base and the GHCR package page, so the exposure was to a
  hostile or intercepting server on that path, but the advisory fails the audit job and the fix is
  a lockfile bump with no code change. `chacha20` moves from the yanked 0.10.1 to 0.10.2 in the
  same update. Both versions resolve under the 1.88 MSRV.

## [1.3.0] - 2026-09-08

### Added

- **A start page on the settings page.** Which page the bare root opens on is now a choice between
  the three nav destinations, stored as a slug in the `settings` table beside the token and the
  interval — the third runtime setting, and still no migration, which is what v3's generic table was
  for.

  Making the root honour it meant giving the repositories dashboard its own path, `/repos`. The
  cheaper-looking option — leave `/` rendering the dashboard and redirect away from it only when the
  setting points elsewhere — strands the dashboard: the nav's "Repositories" link points at `/`, so
  it would redirect straight back out again and the page would be unreachable from inside the app.
  With the split, `/` is a pure redirector and means "my start page" rather than "the dashboard".
  That is also why nothing else had to change: the desktop shortcut the installer writes, the setup
  gate's redirect off a completed wizard, and the wizard's own `hx-redirect` all point at `/` and now
  honour the setting for free.

  The hop is a 303 with `cache-control: no-store`. A permanent redirect would be cached
  indefinitely, so a later change to the setting would appear to do nothing — in the reporter's
  profile only, and irreproducible in a fresh one. The stored value is a slug rather than a path
  because a path could be hand-edited to `/`, which the redirector would follow into a loop; parsing
  through a closed enum makes that unrepresentable, and an unrecognised slug warns and takes the
  default rather than stranding the front page. The nav now renders from the same array the parser
  validates against, so a nav href and a landing path cannot drift apart.

  There is deliberately no environment variable and no `--doctor` line. A start page is a preference
  of whoever reads the pages rather than a statement the deployment makes, and `--doctor` reports
  what can be broken — this cannot be.

### Changed

- The per-period movement badge no longer renders on the "All" period, on the repo page's KPI tiles
  and the analytics portfolio totals. `growth` over the whole history is the last observed reading
  minus the first, which for any repo watchpost has watched since it had nothing is the level again
  — an unlabelled green number sitting directly under the number it restates, and indistinguishable
  from a total to anyone who has not read the code. Every real window keeps its badge, which is
  where a movement figure answers a question the reader asked.

  The spans for the other four periods stay in the markup when "All" is selected, all hidden. A
  period change is a client-side `hidden` flip with no request behind it, so removing them would
  mean a switch back to 30 days had no 30-day figure left to reveal. `.wp-kpi-delta` already
  reserves its row, so a tile keeps its height with the badge empty and switching period does not
  move the layout.

  The leaderboard's `Growth` column is unchanged. It sits under a heading rather than under the
  number it would restate, and blanking it would mean teaching `updatePeriodValues` about `<th>`
  elements for a redundancy the heading already explains.

- The settings page gathers everything it renders in one `Db::call` rather than two, restoring the
  one-call-per-page-render rule the new panel would otherwise have pushed to three. The schedule
  resolver grew a pure half (`resolved`) that takes an already-read value, so the panels' own
  database-reading helpers stay for the fragment swaps that want them.

## [1.2.0] - 2026-08-29

### Added

- **A sync interval on the settings page.** How often watchpost collects is now a field rather than
  a six-field cron expression in a file the container may not be able to write: `10m`, `6h`,
  `1h 30m` — terms add up, and the units are `m`, `h`, `d` and `w`. It is stored in the `settings`
  table beside the token, costing no migration (v3 was made generic for exactly this), and applied
  to the running scheduler, so a change takes effect without a restart. The panel names the next
  cycle, which is what makes the change verifiable rather than a claim.

  The bounds are rejections, not clamps, and both name a real limit. Below 5m a cycle can still be
  running when the next one is due — nothing breaks, because an overlapping tick is dropped, but the
  schedule stops describing what happens. Above 14d the gap is wider than GitHub's traffic
  retention, so days are lost permanently, which is the one thing watchpost exists to prevent.

  Interval schedules are `tokio-cron-scheduler` repeating jobs rather than a cron expression
  synthesized from the interval: an arbitrary duration has no honest six-field spelling, and the
  scheduler tracks a repeating job's next tick, which is where the countdown comes from. Cron stays
  the shape of the default, so an install that sets nothing keeps firing at five past the hour
  rather than at whatever minute the process booted.

  `WATCHPOST_CRON` is unchanged and still wins when set, on the same reasoning as the token: it is
  the deployment's own statement of intent, and a compose file that sets it would otherwise silently
  disagree with a value saved from a browser. In that state the panel is a statement rather than a
  form, and a POST from a stale page writes nothing. `--doctor` reports the effective schedule and
  which of the three sources it came from.

- **An Analytics page** (third nav entry, `/analytics`), answering how the tracked repos are doing
  where the dashboard answers which ones they are. Three sections, and one period selector in the
  header scoping the first two.

  The **portfolio** opens with the current totals — stars, forks, open issues, open PRs, each the
  sum of every tracked repo's latest observed row — over a combined star curve. The curve is built
  by summing each repo's dense carried-forward series in Rust rather than by a cross-repo query:
  `dense_series` is the single definition of what a gap and a carried-forward level mean, and a
  second reader would have been a second definition. It is also faster here, because migration v2
  deliberately dropped the index a `date`-leading scan of `repo_stats` would need. A repo watchpost
  had not started watching contributes nothing to the days before its first reading rather than a
  zero, so its arrival is a step up in the total and never a dip through it.

  The **repo table** ranks every tracked repo by stars, with columns for star growth over the
  selected period, views over it, release downloads to date and GHCR container pulls to date. One
  table with several columns rather than as many "top by X" lists: the portfolio is the same handful
  of repos the dashboard renders as cards, four rankings over five names carry no information, and
  one table answers the cross-question four cannot — that the repo with the most stars gets the
  fewest views. Growth measures from a repo's first *observed* value inside the window, not from the
  window's edge, so a repo first seen halfway through reports a real difference between two real
  readings instead of its whole star count. Downloads are the newest count per release asset summed,
  not a sum of daily rows, which would multiply the same cumulative counter by the number of days it
  was read; container pulls are the newest reading outright, one row already being the whole
  counter. The two distribution columns sit side by side because they answer the same question about
  different distributions — a project shipping an image publishes no release assets, and downloads
  alone said nothing about how far it had travelled. Both come from data the collector was already
  writing and the repo pages were already charting. A column nothing ever filled is not rendered at
  all.

  The **recent-changes feed** lists what moved, one row per repo per UTC day: stars, forks,
  watchers, open issues, open PRs, release downloads and container pulls, each as a signed delta.
  Four rules decide what counts as a change. The predecessor is the last *observed* value rather
  than the previous calendar day, so a sync gap produces one change on the day the next observation
  landed instead of a phantom pair; a first observation is dropped, because the first sync of a
  400-star repo is a reading and "+400 stars" would be a fiction; a zero delta produces no row at
  all; and views and clones are excluded, being per-day rates where the day's own value already is
  the change. Day resolution is what `repo_stats` stores, so the feed renders the entire existing
  history the moment it ships, backfilled star history included.

  No schema migration and no new configuration. The period selector is the repo page's, extracted
  into a module that now owns the allowlist, the parser and the control together — so an option can
  never be offered that the parser then rejects. The chart is the repo page's too: the page ships
  the portfolio total under the series name and canvas id that page already uses, so the bucketing,
  the zoom, the theme following, the tooltip and the gradient all arrive already written and the
  only new client code is a six-line `hidden` flip for the table's period columns.

- **CSV and JSON export per repo** (`Export: CSV · JSON` in the repo page header). Both span the
  whole history and take no period, because the history is the point. The CSV is the chart data
  flattened — one row per UTC day, built from the same dense readers the charts plot, so a cell and
  the same day on a chart are the same number by construction rather than by agreement. The JSON is
  the raw record: observed rows only, no carry-forward, plus the release assets, container pulls,
  referrers, paths and events that have no place in a daily grid, stamped with the schema version
  the file was written at. An unobserved counter is an empty field in the CSV and `null` in the
  JSON, never a `0` — a file that filled gaps with zeroes would re-introduce on the way out the lie
  watchpost refuses to tell on the way in. Sync errors, backoff state and the saved token are
  operational rather than history and appear in neither. Both are plain read-only GETs, and like
  every other page they are unauthenticated. The repo-name half of the filename is sanitised, since
  it is upstream-owned and would otherwise be able to write the response's own headers.

### Changed

- **The repo page leads with KPI tiles over one hero chart.** The grid of four 240px chart cards
  is gone: each observed metric is now a stat tile — its level, and for the carried-forward series
  a per-period delta — above a single full-width chart, and clicking a tile switches which metric
  that chart plots. The switch is an `aria-pressed` and `hidden` flip over canvases already built
  from the one payload the page always shipped, so it costs no request; the tile figures are
  server-rendered per period behind the leaderboard's hidden-span contract, so they are right with
  JS off and a zoom writes no text. The per-period arithmetic (`growth`, `sum_observed`,
  `per_period`, `add_into`) moved from the analytics handler to a shared `src/series.rs` to feed
  both pages from one definition.

- **Daily counts plot as bars.** Views and clones drew ninety spiky points of line into a
  card-width plot and read as scribble; as rounded columns (capped thickness, translucent at rest,
  solid on hover) they read as the discrete daily counts they are. Uniques stay a line over the
  bars, palette slots unchanged, and a null day is a missing bar rather than a zero-height one —
  the same gap discipline `spanGaps: false` kept for lines.

- **Chart chrome recedes.** Gridlines drop to a hairline one step off the card surface in both
  schemes (the changes feed's row borders, which shared the token, now use Pico's own separator);
  the area wash under cumulative lines fades to fully transparent; and the built-in canvas tooltip
  is replaced by an HTML tip styled from app.css — same face as the marker tip, value before
  label, "not observed" for a gap — positioned through the CSSOM, which the zero-inline-style CSP
  permits. A solid grey crosshair marks the hovered column; it is deliberately not dashed, because
  dashes now mean nothing else on the plot.

- **Event markers rest as dots.** The always-on dashed drop lines — the loudest thing on every
  chart — are gone; a marker is its coloured dot at the top of the plot, and the drop line draws
  solid at half strength only while the pointer is in that marker's column. Hover tips, click-to-
  row and kind filtering are unchanged.

- **Analytics totals wear delta badges.** Stars, forks, open issues and open PRs each carry their
  movement over the selected period, measured by `growth` over the same summed dense series the
  portfolio chart plots — an observed flat period reads ±0, an unobserved one an em dash. The
  portfolio chart adopts the hero height.

- **The dashboard is repo cards again.** The recent-changes feed briefly sat above them; at up to
  twenty full-width rows it pushed the repos the page is named after off the first screen, which is
  the wrong trade for a supporting figure. It now lives on the Analytics page, last, under the
  numbers it explains.

## [1.1.0] - 2026-08-20

### Added

- **GHCR container pull counts, auto-detected.** Every sync also fetches each tracked repo's
  public package page (`github.com/{owner}/{repo}/pkgs/container/{name}`) and charts the
  cumulative pull count as a "Container pulls" card on the repo page. Scraped, because no GitHub
  API exposes the number; unauthenticated, so it costs no token scope and no rate budget. A repo
  without a package named after it 404s and is skipped — zero configuration. A failed scrape is a
  partial sync like any failing endpoint, and deliberately does not count toward the total-failure
  verdict that backs a repo off. Schema migration v4 adds the `container_pulls` table (day-keyed,
  monotonic MAX, same rules as release assets).

### Changed

- **The repo charts are redrawn on a validated palette.** Each series is a gradient-filled line on
  a palette checked for colourblind separation and 3:1 contrast against the card surface. The axis
  borders and vertical gridlines are gone, dates read `Aug 19` rather than `2026-08-19`, counts past
  five digits read `12.3K`, and the tooltip takes the card's own surface and ink instead of the
  library default. Event markers drop to a half-strength dashed line under a ringed dot, so a
  marker sits behind the data it annotates rather than across it.

- **Event-kind chips carry their colour on a dot, not in the text.** The label is body ink at every
  size, which frees the palette from having to be readable as small text and lets its two lightest
  slots be used as marks.

- **Chart cards with no observed data are hidden.** A repo that ships only docker images no longer
  shows a blank Downloads pane, and repos without container packages don't get a blank pulls pane;
  the same rule covers views/clones cards where the token lacks traffic permissions. A repo with
  nothing observed at all keeps its existing empty state.

## [1.0.0] - 2026-08-18

First release. Everything below is relative to the pre-release state of the repository, which was
never tagged.

### Added

- One-line install: `curl … | bash` on Linux and macOS, `irm … | iex` on Windows. Both pull a
  published image, write `PUID`/`PGID` so the bind-mounted `data/` is writable whatever the host
  uid is, wait for `/health`, and open the setup page. `scripts/update.sh` updates in place.
- A first-run setup page. An install with no `WATCHPOST_GITHUB_TOKEN` now boots and redirects every
  page to `/setup`, where a pasted token is checked against GitHub before it is saved and
  collection starts immediately. The token can be replaced from the settings page afterwards; only
  its last four characters are ever rendered. An environment token still wins and hides the form.
- Published multi-arch images at `ghcr.io/0xzerolight/watchpost`, `linux/amd64` and `linux/arm64`,
  built on a tag push.
- `PUID`/`PGID`: the container entrypoint aligns the data directory with the host user and drops
  privileges, replacing the manual `chown -R <uid> data` the README used to ask for.
- `WATCHPOST_TZ`: displayed times — "last synced", the `--doctor` rate-limit reset, and the day a
  new event defaults to — render in the configured IANA zone instead of always UTC. Stored dates,
  chart day buckets and `WATCHPOST_CRON` stay UTC.
- Global error toast: a failed request says so instead of failing silently.
- Loading indicators and disabled states on every request that can be waited on.
- Delete confirmation in a real dialog rather than a bare button.
- Visible sort-direction indicators on the sortable tables.
- Skip link, current-page state in the nav, and focus that survives a fragment swap.
- Response compression (gzip).
- Content-hashed asset URLs, served `immutable` for a year and revalidated with a 304.
- Schema migration v2, adding the indexes the page queries actually use.
- Pre-migration backups: the database is copied to `data/watchpost.v{schema}.{timestamp}.bak`
  before a schema upgrade, and the newest three are kept.
- AGPL-3.0-or-later license.

### Changed

- `WATCHPOST_GITHUB_TOKEN` is optional. Missing is no longer a startup error; it is the state the
  setup page exists to resolve. Schema v3 adds a `settings` table to hold a token saved there.
- `--doctor` reports which token is in use and where it came from, and fails an install that has
  none with a pointer to the setup page rather than a request that was never made.
- The pages are rebuilt on one shared component set: real labels on every form field, consistent
  headings, empty states, and a restructured repo, settings and index page.
- Spacing, type and colour are design tokens from a single source; the event-kind chips meet WCAG
  AA contrast.
- A period change re-scales the existing charts instead of rebuilding them.
- Inline event handlers are gone, replaced by delegated listeners.
- The repo overview is one query rather than one per repo, and the delta recompute is bounded to
  the window that can have changed.
- Minimum supported Rust version is 1.88, declared in `Cargo.toml`.
- Docker base images are pinned to explicit versions and the build caches its dependency layer; CI
  runs a locked build, an MSRV check, a Docker build and an advisory audit.

### Fixed

- The Add event form pre-filled the UTC day, so between local midnight and the UTC rollover it
  defaulted to the wrong date.
- A line chart with only one or two observed days drew nothing at all — the Downloads card on a
  repo whose releases were first read this week was an empty plot area under a correctly scaled
  axis. Such points now get a marker.
- Rate-limit classification is limited to 403 and 429; a transient 5xx is retried instead of being
  counted as a rate limit.
- Daily stats record the last observation of the day rather than the intraday maximum.
- Repo writes are transactional, so a failure part-way through no longer leaves a half-written repo.
- A partial sync no longer inflates the error streak and the backoff that follows from it.
- A database written by a newer build is refused at open with the version pair and the fix, instead
  of being served against a schema the binary does not know.
- Backup pruning keys off the embedded timestamp, so a v10 database no longer discards its newest
  backups first.
- The health endpoint verifies the database and queries the live schema.
- Background polls no longer clear the error toast or clobber a pending focus target.
- Enter submits the picker and edit-row forms.
- Sort links carry the client-side zoom instead of resetting it.
- Chart tooltips are clamped to the canvas, reduced-motion preferences are honoured, and the axis
  labels are readable.
- A poisoned mutex is recovered and a panicking handler is caught, rather than taking down the
  worker behind it.
- Configuration is validated at startup: the token, the API base URL and the log filter.

### Security

- Security headers on every response: Content-Security-Policy, X-Content-Type-Options,
  X-Frame-Options, Referrer-Policy and Cross-Origin-Opener-Policy.
- The policy allows no inline script or style at all (`script-src 'self'`, `style-src 'self'`), so
  an injected `<script>` or `onerror=` does not execute even if it survives the escaping.
- The CSRF cookie is checked for the shape this server mints, and carries `Secure` when the request
  arrived over HTTPS plus a 30-day `Max-Age` so it outlives the browser session.
- Repo discovery is a CSRF-gated POST; it used to be a GET that spent API calls as a side effect.
- Error responses carry no internal detail — no paths, no SQL, no upstream error strings.
- There is no authentication, and the README now says so outright: anyone who can reach the port
  has full read and write. Bind it to the loopback or put it behind a proxy that authenticates.
- `compose.yml` publishes to `127.0.0.1:8080` rather than every interface, so the default deployment
  is not reachable from the network.

[1.6.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.6.0
[1.5.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.5.0
[1.4.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.4.0
[1.3.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.3.0
[1.2.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.2.0
[1.1.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.1.0
[1.0.0]: https://github.com/0xzerolight/watchpost/releases/tag/v1.0.0
