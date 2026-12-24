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
    if [ -f .env ] && grep -q 'WATCHPOST_VERSION' docker-compose.yml; then
        pinned="$(sed -n "s/^WATCHPOST_VERSION=[\"']\{0,1\}\([0-9A-Za-z_.-]\{1,\}\).*/\1/p" .env | tail -n 1)"
    fi
    if [ -n "$pinned" ] && [ "$pinned" != "latest" ]; then
        echo "[!] The image is pinned to $pinned. To move on, change or remove WATCHPOST_VERSION in $INSTALL_DIR/.env and re-run."
    fi
    echo "[+] Pulling the image..."
    docker compose pull
    echo "[+] Restarting..."
    docker compose up -d
    echo "[+] watchpost updated. Log: cd $INSTALL_DIR && docker compose logs -f"
}

main "$@"
