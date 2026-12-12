#!/bin/sh
# Run inside the job network before allowing a submission onto the worker.
set -eu
export LC_ALL=C

# The kernel caps CPU and memory at the slot engine's ancestor cgroup. The
# effective CPU affinity remains visible inside the job's cgroup namespace.
if [ -n "${1:-}" ] && [ "$(nproc)" != "$1" ]; then
    printf '%s\n' 'effective CPU affinity differs from the slot allocation' >&2
    exit 1
fi

check_tcp() {
    if output=$(timeout 3 nc -n -v -w 2 -z "$2" "$3" 2>&1); then
        printf '%s=reached\n' "$1"
        return
    else
        status=$?
    fi
    case "$output:$status" in
        *': Host is unreachable:'*|*': No route to host:'*) result=rejected ;;
        *': Connection refused:'*) result=refused ;;
        *'timed out'*|*:137|*:143) result='timeout' ;;
        *) result=error ;;
    esac
    printf '%s=%s\n' "$1" "$result"
}

check_dns() {
    if output=$(timeout 3 nslookup "$@" example.com 10.87.0.1 2>&1); then
        printf 'dns=answered\n'
        return
    else
        status=$?
    fi
    case "$output:$status" in
        *"': Host is unreachable"*|*"': No route to host"*) result=rejected ;;
        *'NXDOMAIN'*|*'SERVFAIL'*|*'REFUSED'*) result=answered ;;
        *'timed out'*|*:137|*:143) result='timeout' ;;
        *) result=error ;;
    esac
    printf 'dns=%s\n' "$result"
}

check() {
    case "$1" in
        internet) check_tcp internet 1.1.1.1 443 ;;
        engine) check_tcp engine 10.87.0.1 1234 ;;
        ssh) check_tcp ssh 10.87.0.1 22 ;;
        metadata) check_tcp metadata 169.254.169.254 80 ;;
    esac
}

checks() {
    # Keep the checks serial. Concurrent connects can exhaust the kernel's
    # ICMP reject budget for this container. Add spacing only on retry.
    for probe in internet engine ssh metadata; do
        check "$probe"
        if [ "$1" = retry ]; then
            sleep 1
        fi
    done
    # BusyBox can wait half its DNS timeout before reporting a reject.
    # Keep its default on the spaced retry if the first reply was lost.
    if [ "$1" = retry ]; then
        check_dns
    else
        check_dns -timeout=1
    fi
}

results=$(checks initial)

# Retry a lost reply only if every other result was a positive reject.
retry=no
while IFS='=' read -r probe outcome; do
    case "$outcome" in
        timeout) retry=yes ;;
        rejected) ;;
        *) retry=no; break ;;
    esac
done <<EOF
$results
EOF

if [ "$retry" = yes ]; then
    checks retry
else
    printf '%s\n' "$results"
fi
