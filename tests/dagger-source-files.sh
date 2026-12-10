#!/usr/bin/env bash
# Run against the dedicated linux/amd64 Dagger test engine.
# Usage: bash tests/dagger-source-files.sh BUILDPOOL_BINARY DAGGER_ENGINE
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 BUILDPOOL_BINARY DAGGER_ENGINE" >&2
    exit 2
fi

buildpool=$1
engine=$2
address="127.0.0.1:${BUILDPOOL_TEST_PORT:-27348}"
server="http://$address"
image=busybox:1.37.0-musl@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478
root=$(mktemp -d)
controller=

cleanup() {
    if [[ -n "$controller" ]]; then
        kill "$controller" 2>/dev/null || true
        wait "$controller" 2>/dev/null || true
    fi
    rm -rf "$root"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

checkout="$root/checkout"
archive="$root/ci-archive"
mkdir -p "$checkout/empty" "$checkout/nested/deeper" "$archive"
git init -q "$checkout"
printf 'ignored.txt\n' >"$checkout/.gitignore"
printf 'ignored\n' >"$checkout/ignored.txt"
printf '/local-only\nanywhere\n' >"$checkout/nested/.gitignore"
printf 'nested ignore\n' >"$checkout/nested/local-only"
printf 'nested ignore\n' >"$checkout/nested/anywhere"
printf 'nested ignore\n' >"$checkout/nested/deeper/anywhere"
printf 'allowed\n' >"$checkout/nested/deeper/local-only"
printf 'excluded\n' >"$checkout/excluded.txt"
printf 'private\n' >"$checkout/.env"
printf 'old\n' >"$checkout/value"
printf 'removed\n' >"$checkout/deleted"
printf '#!/bin/sh\nexit 0\n' >"$checkout/program"
chmod 755 "$checkout/program"
ln -s value "$checkout/alias"
dd if=/dev/urandom of="$checkout/unchanged.bin" bs=1048576 count=16 status=none
source_digest=$(sha256sum "$checkout/unchanged.bin")
source_digest=${source_digest%% *}
tar -C "$checkout" --exclude='./.git' -cf - . | tar -C "$archive" -xf -
printf 'new\n' >"$archive/value"
touch -r "$checkout/value" "$archive/value"
rm "$archive/deleted"
chmod 644 "$archive/program"

config="$root/buildpool.toml"
cat >"$config" <<TOML
default_platform = "linux/amd64"
source_file_cache = true
source_scoped_caches = ["test"]

[[workers]]
name = "dagger-test"
provider = "aws"
platform = "linux/amd64"
slots = 2
engine = "$engine"
TOML

unset BUILDPOOL_SERVER
export BUILDPOOL_API_TOKEN
BUILDPOOL_API_TOKEN=$(openssl rand -hex 32)
"$buildpool" --config "$config" --state-dir "$root/state" serve \
    --listen "$address" --workspace-root "$root" --database "$root/controller.sqlite" \
    --max-in-flight 2 >"$root/controller.log" 2>&1 &
controller=$!
for ((attempt = 1; ; attempt++)); do
    if "$buildpool" --server "$server" jobs list >/dev/null 2>&1; then
        break
    fi
    if [[ "$attempt" == 50 ]] || ! kill -0 "$controller" 2>/dev/null; then
        cat "$root/controller.log" >&2
        exit 1
    fi
    sleep 0.1
done

probe() {
    local path=$1 value=$2 permissions=$3 cache=$4
    "$buildpool" --server "$server" run --source "$path" --image "$image" --fresh \
        --exclude excluded.txt --cache test=/probe-cache -- sh -ec '
            test "$(cat value)" = "$1"
            test -L alias && test "$(cat alias)" = "$1"
            test -d empty
            test ! -e .git && test ! -e .env && test ! -e ignored.txt && test ! -e excluded.txt
            test ! -e nested/local-only && test ! -e nested/anywhere && test ! -e nested/deeper/anywhere
            test -f nested/deeper/local-only
            printf "%s  unchanged.bin\n" "$2" | sha256sum -c
            if [ "$1" = old ]; then test -f deleted; else test ! -e deleted; fi
            if [ "$3" = executable ]; then test -x program; else test ! -x program; fi
            if [ "$4" = warm ]; then test -e /probe-cache/marker; else test ! -e /probe-cache/marker; fi
            touch /probe-cache/marker
        ' probe "$value" "$source_digest" "$permissions" "$cache"
}

check_loopback=0
if [[ "$engine" == tcp://127.0.0.1:* && -r /sys/class/net/lo/statistics/tx_bytes ]]; then
    check_loopback=1
    before=$(< /sys/class/net/lo/statistics/tx_bytes)
fi
probe "$checkout" old executable cold
if [[ "$check_loopback" == 1 ]]; then
    after_cold=$(< /sys/class/net/lo/statistics/tx_bytes)
fi
probe "$archive" new readonly cold
if [[ "$check_loopback" == 1 ]]; then
    after_warm=$(< /sys/class/net/lo/statistics/tx_bytes)
    cold_bytes=$((after_cold - before))
    warm_bytes=$((after_warm - after_cold))
    printf 'engine loopback bytes cold=%d warm=%d\n' "$cold_bytes" "$warm_bytes"
    test "$warm_bytes" -lt "$((cold_bytes / 4))"
fi

probe "$checkout" old executable warm &
first=$!
probe "$archive" new readonly warm &
second=$!
wait "$first"
wait "$second"

complex="$root/complex-archive"
mkdir "$complex"
printf '*.txt\n!keep.txt\n' >"$complex/.gitignore"
touch "$complex/keep.txt" "$complex/ignore.txt"
"$buildpool" --server "$server" run --source "$complex" --image "$image" --fresh \
    -- sh -ec 'test -f keep.txt && test ! -e ignore.txt'

python3 - "$root/controller.sqlite" <<'PY'
import sqlite3
import sys

with sqlite3.connect(sys.argv[1]) as connection:
    attempts = connection.execute(
        "SELECT outcome, json_extract(record, '$.timing.source_file_cache') "
        "FROM attempts ORDER BY job_id"
    ).fetchall()
    assert attempts[:2] == [('passed', 1)] * 2, attempts
    assert len(attempts) == 5 and all(outcome == 'passed' for outcome, _ in attempts), attempts
    assert attempts[-1] == ('passed', 0), attempts
PY
