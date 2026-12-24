#!/bin/sh
# watchpost container entrypoint.
#
# A bind-mounted ./data keeps its HOST ownership, so a host user whose uid is
# not the image's 1000 cannot write it and the database fails to open. Started
# as root, this aligns the data directory with the host-supplied PUID/PGID and
# then drops to that user, so the binary never runs as root. Started as a
# non-root user already (a compose `user:` override), it cannot chown anything,
# so it checks writability and fails with the fix rather than letting sqlite
# report "unable to open database file" from deep inside startup.
set -eu

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"
DATA_DIR="/app/data"

case "$PUID" in *[!0-9]*) echo "ERROR: PUID must be numeric (got '$PUID')" >&2; exit 1;; esac
case "$PGID" in *[!0-9]*) echo "ERROR: PGID must be numeric (got '$PGID')" >&2; exit 1;; esac

if [ "$PUID" = "0" ]; then
    echo "WARNING: PUID=0 — watchpost will run as root, which defeats the privilege drop" >&2
fi

# WATCHPOST_DB_PATH is a documented setting, and an absolute or relocated value
# can put the database outside the bind mount — at a directory the handling
# below would otherwise never touch, leaving it root-owned.
db_path="${WATCHPOST_DB_PATH:-$DATA_DIR/watchpost.db}"
case "$db_path" in
    /*) db_dir="$(dirname "$db_path")" ;;        # absolute — use as-is
    *)  db_dir="/app/$(dirname "$db_path")" ;;   # relative — resolved from /app
esac
# When it already lives inside the data volume the handling below covers it;
# collapsing to DATA_DIR keeps the common case touching a single path.
case "$db_dir/" in
    "$DATA_DIR"/* | "$DATA_DIR/") db_dir="$DATA_DIR" ;;
esac

# Not root: no chown is possible, so report what a host would have to fix.
if [ "$(id -u)" != "0" ]; then
    for dir in "$DATA_DIR" "$db_dir"; do
        mkdir -p "$dir" 2>/dev/null || true
        if ! { touch "$dir/.wtest" 2>/dev/null && rm -f "$dir/.wtest"; }; then
            echo "ERROR: $dir is not writable by uid=$(id -u) gid=$(id -g)" >&2
            echo "       (owned by uid=$(stat -c %u "$dir" 2>/dev/null || echo '?')" \
                 "gid=$(stat -c %g "$dir" 2>/dev/null || echo '?'))." >&2
            echo "       The container is not running as root, so it cannot fix this itself." >&2
            echo "       On the host:  chown -R $(id -u):$(id -g) <the directory mounted at $dir>" >&2
            echo "       or drop the compose 'user:' override and set PUID/PGID instead." >&2
            exit 1
        fi
    done
    exec "$@"
fi

# Every entry is checked, not just the directory: a backup restored with
# `sudo cp` is a root-owned database inside a correctly owned ./data. Only the
# entries that are wrong are touched, and -h keeps a symlink from redirecting
# the chown outside the volume.
mkdir -p "$DATA_DIR"
# An entry that cannot be read or changed (a read-only mount, a root-squashed
# share) only warns: a database that is really unwritable fails in the binary
# with its own error, and anything else under data/ is not ours to insist on.
find "$DATA_DIR" \( ! -user "$PUID" -o ! -group "$PGID" \) -exec chown -h "$PUID:$PGID" {} + ||
    echo "WARNING: could not fix the ownership of everything in $DATA_DIR" >&2

# A relocated database may sit in a directory shared with other things, so only
# that directory and the database's own files change hands, never the rest.
if [ "$db_dir" != "$DATA_DIR" ]; then
    mkdir -p "$db_dir"
    if [ "$(cd "$db_dir" && pwd -P)" = "/" ]; then
        echo "ERROR: WATCHPOST_DB_PATH=$db_path puts the database in /, which this will not take over." >&2
        echo "       Give it a directory of its own, e.g. /app/data/watchpost.db." >&2
        exit 1
    fi
    for path in "$db_dir" "$db_dir/$(basename "$db_path")"*; do
        [ ! -e "$path" ] || chown -h "$PUID:$PGID" "$path"
    done
fi

exec su-exec "$PUID:$PGID" "$@"
