#!/usr/bin/env bash
set -euo pipefail

bootstrap=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../ops/worker" && pwd)/bootstrap.sh
status=0
BUILDPOOL_RUNTIME_REAPPLY=unknown bash "$bootstrap" >/dev/null 2>&1 || status=$?
[[ "$status" == 2 ]]

# Read the real preflight function. Host services, packages and Docker state
# stand in for the external facilities it inspects on an enrolled worker.
source <(awk '/^runtime_reapply_prerequisites\(\) / {inside=1} inside {print} inside && /^}$/ {exit}' "$bootstrap")
staged=$(mktemp)
trap 'rm -f -- "$staged"' EXIT
printf '%s\n' 'tested egress executable' >"$staged"
BUILDPOOL_STAGED_EGRESS=$staged
BUILDPOOL_EGRESS_PUBLIC_KEY=test-key
EGRESS_SHA256=$(shasum -a 256 "$staged" | awk '{print $1}')
ENGINE_IMAGE=image@sha256:checked
tailnet_client= tailnet_suffix= slot_count= slot_port= engine_port=1234
missing_package= wrong_mount= extra_engine=

grep() {
  if [[ "${*: -1}" == /etc/os-release ]]; then return 0; fi
  command grep "$@"
}
dpkg-query() {
  if [[ "${*: -1}" == "$missing_package" ]]; then printf '%s\n' not-installed; else printf '%s\n' installed; fi
}
id() { [[ "$*" == buildpool-egress ]]; }
systemctl() {
  case "$*" in
    'is-active --quiet docker.service'|'is-active --quiet buildpool-firewall.service') return 0 ;;
    'is-active --quiet buildpool-tailscale-worker.service') return 1 ;;
    'show --property LoadState --value buildpool-egress.service') printf '%s\n' loaded ;;
    *) return 2 ;;
  esac
}
cmp() { [[ "$1 $2" == '-s /etc/buildpool/egress.pub' ]]; }
sha256sum() { shasum -a 256; }
docker() {
  case "$*" in
    "image inspect $ENGINE_IMAGE"|'volume inspect dagger-engine-cache') return 0 ;;
    "ps -a --format {{.Names}}") printf '%s\n' dagger-engine ;;
    "ps -a --filter label=buildpool.slot-engine=true --format {{.Names}}") printf '%s' "$extra_engine" ;;
    *'.Args'*) printf '%s\n' '--addr tcp://127.0.0.1:1234 --network-name dagger' ;;
    *'.Mounts'*) printf '%s\n' "${wrong_mount:-dagger-engine-cache}" ;;
    *'.Config.Labels'*) return 0 ;;
    *) return 2 ;;
  esac
}

runtime_reapply_prerequisites
for problem in package mount container; do
  missing_package= wrong_mount= extra_engine=
  case "$problem" in
    package) missing_package=docker.io ;;
    mount) wrong_mount=unknown-cache ;;
    container) extra_engine=unreviewed-engine ;;
  esac
  if runtime_reapply_prerequisites; then
    printf 'Runtime-only preflight accepted an unsupported %s.\n' "$problem" >&2
    exit 1
  fi
done
