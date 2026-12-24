# Security

## No authentication

**There is no authentication.** No login, no users, no API key: anyone who can reach the port gets
the whole app — every metric, plus write access to events, to the tracked-repo list and to the
sync button. Syncing spends the token's GitHub rate budget, so an open instance is also a way for
a stranger to exhaust it. The token itself is never shown beyond its last four characters (see
[below](#what-the-token-can-reach)), but everything it can read is on the page.

The setup page is part of that surface. On an install that has never been given a token, anyone
who can reach the port can supply one; on a configured install, anyone who can reach it can
replace it. That is the same exposure the sync button and the event forms already carry, and it
has the same answer: keep the port on the loopback, and put authentication in front of it before
widening. Setting `WATCHPOST_GITHUB_TOKEN` in the environment closes the browser path completely —
an environment token wins over a saved one, and the settings page then offers no form at all.

Both defaults keep the port private. Outside Docker `WATCHPOST_HOST` is `127.0.0.1`, and both
compose files publish to `127.0.0.1:8080`. The container itself listens on `0.0.0.0` — that is
what makes publishing work at all — but the host offers the port to the loopback and nowhere else,
so as shipped nothing on your network can reach it.

Widening that is one line, and worth a moment's thought first:

```yaml
ports:
  - "8080:8080"      # every interface on the host
```

Do that only behind a reverse proxy that does the authenticating. Otherwise leave it on the
loopback and reach it through an SSH tunnel. Do not expose it directly.

### DNS rebinding

**The loopback does not keep out your own browser.** watchpost answers whatever `Host` a request
names. A malicious page you have open can point its own domain name at `127.0.0.1`, or at
watchpost's address on your network, and the browser then takes watchpost for part of that site. The
page can read everything watchpost shows and submit its forms; the CSRF check does not help, because
it only stops *other* sites. Some browsers and DNS resolvers block this, but do not count on it.

What stops it is a reverse proxy that checks `Host`: it serves watchpost under the one hostname you
use and refuses every other. The proxy must be the only way in, so do not publish watchpost's own
port as well. Without a proxy, stay on the loopback: only a browser on the same machine, or on one
with an SSH tunnel to it, can then be used this way, and not every browser on your network.

## Behind a TLS-terminating proxy

**Forward `X-Forwarded-Proto: https`.** The CSRF cookie is marked `Secure` only when that header
says the browser spoke HTTPS; setting it unconditionally would make the cookie invisible to a
plain-HTTP deployment and 403 every POST there. Only the first hop's value is read.

## What the token can reach

Only the token's last four characters are ever shown: on the settings page, in `--doctor`, and, for
a token set in the environment, in the startup log. For an environment token the last two also give
its length. That protects the credential itself, not what it unlocks. Everything the token can read is
on the page, so the token's scope is the instance's blast radius — grant it the four read
permissions the README lists and nothing more.

## Backups

**Backups are taken on migration, not on a schedule.** Before a schema upgrade the database is
copied to `data/watchpost.v{schema}.{timestamp}.bak` and the newest three are kept. That copy goes
through SQLite's backup API, so it is consistent even if a write is in flight.

For backups of your own, copying `data/watchpost.db` is not enough. WAL mode means committed data
can still be sitting in the `watchpost.db-wal` sidecar, so a copy of the main file alone is stale at
best and torn at worst. Let watchpost take the copy, which works while it runs:

```sh
docker compose exec -u "$(id -u)" watchpost watchpost --backup data/snapshot.db
```

`-u` makes the file yours rather than root's. The path is inside the container, where only `data/`
is shared with the host. An existing file is never overwritten, and a failure exits non-zero. Move
the copy to another disk: one that sits beside the database is lost with it. In PowerShell on Windows,
leave out `-u "$(id -u)"`.

A token saved in the browser is stored in plaintext in the database, and so in every backup of it.
watchpost makes the database, its sidecars and its own backups readable by their owner only; treat a
copy you take yourself as a credential. Setting `WATCHPOST_GITHUB_TOKEN` instead keeps the token out
of the database.

### Restoring

Any of these files restores the same way, and replaces everything collected since it was taken:

```sh
docker compose down
rm -f data/watchpost.db-wal data/watchpost.db-shm
cp data/snapshot.db data/watchpost.db
docker compose up -d
```

Do not skip the `rm`: sidecars left from the newer database can corrupt the restored one. A copy
from an older version is upgraded at startup, after a backup of its own. One from a newer version is
refused, so update watchpost first. In PowerShell the `rm` line is
`Remove-Item data/watchpost.db-wal, data/watchpost.db-shm -Force -ErrorAction Ignore`.

## Reporting a vulnerability

Report privately through GitHub's
[security advisories](https://github.com/0xzerolight/watchpost/security/advisories/new) rather than
opening a public issue.
