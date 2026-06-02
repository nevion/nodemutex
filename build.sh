#!/usr/bin/env bash
# Clean-target build + install + daemon restart for nodemutex.
# Cleans target first so the installed binary always matches the current source
# (incremental builds have shipped a stale binary before — the "ERR invalid slot
# count" multi-line-label bug was fixed in source but never rebuilt/installed).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here"

echo "[nodemutex] cargo clean"
cargo clean
echo "[nodemutex] cargo build --release"
cargo build --release
echo "[nodemutex] install -> /usr/local/bin/nodemutex"
sudo install -m755 target/release/nodemutex /usr/local/bin/nodemutex
echo "[nodemutex] restart daemon"
sudo systemctl restart nodemutex
sleep 1
echo "[nodemutex] installed: $(stat -c '%y' /usr/local/bin/nodemutex | cut -d. -f1)"
