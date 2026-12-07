#!/bin/sh
# Run inside the job network before allowing a submission onto the worker.
set -eu
export LC_ALL=C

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
    if output=$(timeout 3 nslookup example.com 10.87.0.1 2>&1); then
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

check_tcp internet 1.1.1.1 443 &
check_tcp engine 10.87.0.1 1234 &
check_tcp ssh 10.87.0.1 22 &
check_tcp metadata 169.254.169.254 80 &
check_dns &
wait
