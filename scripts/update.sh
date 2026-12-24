#!/usr/bin/env bash
# Update an existing watchpost install in place.
# Usage: curl -fsSL https://raw.githubusercontent.com/0xzerolight/watchpost/main/scripts/update.sh | bash
#
# No backup step: the database is copied before any schema migration the new
# image performs, and the newest three copies are kept (see the README).
set -euo pipefail

# Everything runs from main, called on the last line, so a download cut off
# part-way through `curl | bash` runs nothing.
main() {
    INSTALL_DIR="${WATCHPOST_DIR:-$HOME/watchpost}"

    if [ ! -f "$INSTALL_DIR/docker-compose.yml" ]; then
        echo "[x] No watchpost install found at $INSTALL_DIR" >&2
        echo "    Set WATCHPOST_DIR to point at yours." >&2
        exit 1
    fi

    cd "$INSTALL_DIR"
    pinned=""
    if [ -f .env ]; then
        pinned="$(sed -n "s/^WATCHPOST_VERSION=[\"']\{0,1\}\([0-9A-Za-z_.-]\{1,\}\).*/\1/p" .env | tail -n 1)"
    fi
    # Compose prefers the shell's value, even an empty one, to .env, and the next
    # plain `docker compose up -d` would go back to .env: possibly an older image,
    # which refuses a database the newer one has upgraded.
    if [ -n "${WATCHPOST_VERSION:-}" ] && [ "$WATCHPOST_VERSION" != "${pinned:-latest}" ]; then
        echo "[x] Nothing was updated: this script runs the version set in $INSTALL_DIR/.env (${pinned:-latest}), not WATCHPOST_VERSION=$WATCHPOST_VERSION from the environment." >&2
        echo "    To change version, run the installer with WATCHPOST_VERSION set: it saves the value." >&2
        exit 1
    fi
    unset WATCHPOST_VERSION
    if [ -n "$pinned" ] && [ "$pinned" != "latest" ]; then
        # The compose files up to v1.5.0 name the "latest" image outright, and
        # this script does not replace the file.
        if grep -q 'WATCHPOST_VERSION' docker-compose.yml; then
            echo "[!] The image is pinned to $pinned. To move on, change or remove WATCHPOST_VERSION in $INSTALL_DIR/.env and re-run."
        else
            echo "[!] docker-compose.yml does not read WATCHPOST_VERSION: the $pinned in $INSTALL_DIR/.env has no effect. Re-run the installer once to make it count."
        fi
    fi
    echo "[+] Pulling the image..."
    docker compose pull
    echo "[+] Restarting..."
    docker compose up -d
    echo "[+] watchpost updated. Log: cd $INSTALL_DIR && docker compose logs -f"
}

main "$@"
