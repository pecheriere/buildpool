#!/usr/bin/env bash
# Verify the durable pause through the CLI on a dedicated linux/amd64 test engine.
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s BUILDPOOL_BINARY DAGGER_ENGINE\n' "$0" >&2
    exit 2
fi

buildpool=$1
engine=$2
address="127.0.0.1:${BUILDPOOL_TEST_PORT:-28347}"
server="http://$address"
root=$(mktemp -d)
controller=

cleanup() {
    if [[ -n "$controller" ]]; then
        kill "$controller" 2>/dev/null || true
        wait "$controller" 2>/dev/null || true
    fi
    rm -rf -- "$root"
}
trap cleanup EXIT

mkdir "$root/source"
printf '%s\n' 'maintenance smoke fixture' >"$root/source/fixture"
printf '%s\n' 'default_platform = "linux/amd64"' '[[workers]]' \
    'name = "rehearsal-engine"' 'provider = "aws"' 'platform = "linux/amd64"' \
    'slots = 1' "engine = \"$engine\"" >"$root/buildpool.toml"

BUILDPOOL_API_TOKEN=$(openssl rand -hex 32)
BUILDPOOL_MAINTENANCE_TOKEN=$(openssl rand -hex 32)
export BUILDPOOL_API_TOKEN BUILDPOOL_MAINTENANCE_TOKEN

remote() {
    "$buildpool" --server "$server" "$@"
}

wait_until() {
    local limit=$((SECONDS + 90))
    until "$@"; do
        if ((SECONDS >= limit)) || ! kill -0 "$controller" 2>/dev/null; then
            printf 'Controller did not reach expected state: %s\n' "$1" >&2
            tail -30 "$root/controller.log" >&2
            return 1
        fi
        sleep 0.1
    done
}

ready() {
    remote jobs list >/dev/null 2>&1
}

start_controller() {
    "$buildpool" --config "$root/buildpool.toml" --state-dir "$root/state" serve \
        --listen "$address" --workspace-root "$root" --database "$root/controller.sqlite" \
        --max-in-flight 1 "$@" >>"$root/controller.log" 2>&1 &
    controller=$!
    wait_until ready
}

job_status() {
    remote jobs show "$1" | jq -e --arg expected "$2" '.status == $expected' >/dev/null
}

drained() {
    remote maintenance status | jq -e '.safe_to_stop' >/dev/null
}

submit() {
    remote run --source "$root/source" --image alpine:3.22 --detach --fresh \
        --wait-seconds 90 --timeout-seconds 60 "$@"
}

start_controller
# This is the workload being drained. The test waits on controller state.
active_id=$(submit --output result.txt --out "$root/export.txt" \
    -- sh -ec 'sleep 8 && printf "%s\n" completed >result.txt')
wait_until job_status "$active_id" running
remote maintenance worker-pause rehearsal-engine 1 |
    jq -e '.leases == 1 and .safe_to_stop == false' >/dev/null
remote maintenance pause 1 | jq -e '.running == 1 and .safe_to_stop == false' >/dev/null

queued_id=$(submit --idempotency-key maintenance-smoke -- true)
cancelled_id=$(submit -- true)
job_status "$queued_id" queued
remote jobs cancel "$cancelled_id" | jq -e '.status == "cancelled"' >/dev/null
wait_until drained
paused_since=$(remote maintenance status | jq -er .paused_since_ms)
read -r database_device database_inode < <(stat -c '%d %i' "$root/controller.sqlite")
printf '{"generation":1,"paused_since_ms":%s,"database_device":%s,"database_inode":%s}\n' \
    "$paused_since" "$database_device" "$database_inode" >"$root/pause.json"
job_status "$active_id" succeeded
[[ $(<"$root/export.txt") == completed ]]
kill "$controller"
wait "$controller"
controller=

startup_status=0
timeout 10 "$buildpool" --config "$root/buildpool.toml" serve \
    --listen "$address" --workspace-root "$root" --database "$root/other.sqlite" \
    --startup-pause-file "$root/pause.json" \
    >>"$root/controller.log" 2>&1 || startup_status=$?
if [[ "$startup_status" != 125 || -e "$root/other.sqlite" ]]; then
    printf 'Startup guard did not reject the unrelated database (exit %s)\n' "$startup_status" >&2
    tail -30 "$root/controller.log" >&2
    exit 1
fi
start_controller --startup-pause-file "$root/pause.json"
remote maintenance status | jq -e '.generation == 1 and .safe_to_stop and .queued == 1' >/dev/null
remote maintenance worker-status rehearsal-engine |
    jq -e '.generation == 1 and .safe_to_stop and .leases == 0' >/dev/null
job_status "$queued_id" queued
job_status "$cancelled_id" cancelled
[[ $(submit --idempotency-key maintenance-smoke -- true) == "$queued_id" ]]
if [[ "${BUILDPOOL_REHEARSE_TEST_ENGINE_RESTART:-0}" == 1 ]]; then
    docker restart dagger-engine >/dev/null
    printf 'Dedicated Dagger engine restarted after its worker drain\n'
fi
remote maintenance worker-resume rehearsal-engine 1 | jq -e '.paused_since_ms == null' >/dev/null
rm "$root/pause.json"
remote maintenance resume 1 | jq -e '.paused_since_ms == null' >/dev/null
wait_until job_status "$queued_id" succeeded
printf 'Controller pause, restart, export and queue recovery passed\n'
