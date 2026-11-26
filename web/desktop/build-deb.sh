#!/usr/bin/env bash
# Builds the Ubuntu package: web/desktop/build-deb.sh → core/target/debian/openmailbox_*.deb
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
docker build -q -t omw-desktop-build -f "$root/web/desktop/build.Dockerfile" "$root/web/desktop" >/dev/null
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -e CARGO_HOME=/tmp/cargo -e RUSTUP_TOOLCHAIN=1.99.1 \
  -v "$root":/repo -w /repo/core omw-desktop-build \
  sh -c 'cp -r /usr/local/cargo/bin /tmp/cargo-bin && PATH=/tmp/cargo-bin:$PATH cargo deb -p mail-desktop'
ls -1 "$root"/core/target/debian/*.deb
