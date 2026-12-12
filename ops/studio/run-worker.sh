#!/bin/bash
set -euo pipefail
export PATH="/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export COLIMA_HOME=/Volumes/Containers/colima
test -f "$COLIMA_HOME/buildpool/colima.yaml"
if ! colima status -p buildpool >/dev/null 2>&1; then
    colima start buildpool --activate=false
fi
cd "$HOME/Library/Application Support/Buildpool"
exec /usr/bin/ssh -F "$COLIMA_HOME/_lima/colima-buildpool/ssh.config" -S none -o ControlMaster=no -o ExitOnForwardFailure=yes -o StreamLocalBindUnlink=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -N -L "$PWD/engine.sock:/var/lib/buildpool-engine/engine.sock" lima-colima-buildpool
