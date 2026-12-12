#!/bin/bash
set -euo pipefail
export TART_HOME=/Volumes/Containers/buildpool-tart
export TART_NO_AUTO_PRUNE=1
test -d /Volumes/Containers
umask 077
mkdir -p "$TART_HOME"
# ghcr.io/cirruslabs/macos-golden-gate-xcode:27.2
image=ghcr.io/cirruslabs/macos-golden-gate-xcode@sha256:d7641b1d985fd53fbac071c663bf249007b9b387e16b7d576144588acb1d93f9
base=buildpool-golden-gate
if ! tart get "$base" >/dev/null 2>&1; then
    tart clone "$image" "$base"
    tart set "$base" --cpu 6 --memory 16384
fi
tart get "$base" --format json
