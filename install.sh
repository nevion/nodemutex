#!/bin/bash
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "install.sh only configures the systemd service on Linux."
  echo "Build with cargo and run 'nodemutex server' manually on this platform."
  exit 1
fi

echo "Building nodemutex (release)..."
cargo build --release --manifest-path="$(dirname "$0")/Cargo.toml"

echo "Installing binary to /usr/local/bin/nodemutex..."
sudo install -m 0755 "$(dirname "$0")/target/release/nodemutex" /usr/local/bin/nodemutex
if command -v setcap >/dev/null 2>&1; then
  echo "Granting CAP_DAC_OVERRIDE to /usr/local/bin/nodemutex..."
  sudo setcap cap_dac_override+ep /usr/local/bin/nodemutex
fi

echo "Installing systemd unit..."
sudo install -m 0644 "$(dirname "$0")/nodemutex.service" /etc/systemd/system/nodemutex.service

echo "Reloading systemd and enabling service..."
sudo systemctl daemon-reload
sudo systemctl enable --now nodemutex.service

echo "Done. Status:"
systemctl status nodemutex.service --no-pager
