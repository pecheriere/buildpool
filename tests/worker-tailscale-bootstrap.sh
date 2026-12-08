#!/usr/bin/env bash
set -euo pipefail

bootstrap=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../ops/worker" && pwd)/bootstrap.sh

for settings in 'client-only|' '|tail.example.net' 'invalid client|tail.example.net' \
    'valid-client|bad..example.net' 'valid-client|-bad.example.net'; do
    IFS='|' read -r client suffix <<<"$settings"
    result=0
    BUILDPOOL_EGRESS_PUBLIC_KEY='' BUILDPOOL_TAILSCALE_CLIENT_ID="$client" \
        BUILDPOOL_TAILSCALE_DNS_SUFFIX="$suffix" bash "$bootstrap" >/dev/null 2>&1 || result=$?
    if [[ "$result" != 2 ]]; then
        printf 'Expected invalid Tailscale settings to exit 2, got %s for %s\n' "$result" "$settings" >&2
        exit 1
    fi
done
