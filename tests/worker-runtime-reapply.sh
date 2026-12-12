#!/usr/bin/env bash
set -euo pipefail

bootstrap=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../ops/worker" && pwd)/bootstrap.sh
status=0
BUILDPOOL_RUNTIME_REAPPLY=unknown bash "$bootstrap" >/dev/null 2>&1 || status=$?
[[ "$status" == 2 ]]

# Read the real preflight functions. Host services, packages and Docker state
# stand in for the external facilities it inspects on an enrolled worker.
source <(awk '
  /^(planned_slot_cpuset|current_slot_layout_matches|slot_limits_match|tailscale_bindings|tailscale_worker_identity|tailscale_no_funnel|tailscale_private_routes|runtime_tailscale_ready|runtime_reapply_prerequisites)\(\) / {inside=1}
  inside {print}
  inside && /^}$/ {inside=0}
' "$bootstrap")
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
staged=$scratch/staged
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
    'is-active --quiet buildpool-tailscale-worker.service') [[ -n "$tailnet_client" ]] ;;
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
    *'.Args'*) printf '%s\n' "--addr tcp://127.0.0.1:$engine_port --network-name dagger" ;;
    *'.Mounts'*) printf '%s\n' "${wrong_mount:-dagger-engine-cache}" ;;
    *'.Config.Labels'*) return 0 ;;
    *'.HostConfig.CpusetCpus'*) printf '%s\n' "2000000000 4294967296 $observed_cpuset fake-engine 0" ;;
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
missing_package= wrong_mount= extra_engine=

slot_cpus=2 slot_memory=4096 host_cpus=1
cpu_ids=(0 2 4 5 8)
observed_cpuset=2,4
current_slot_layout_matches 0 dagger-engine
if current_slot_layout_matches 0 dagger-engine running; then
  printf '%s\n' 'Post-start verification accepted a stopped engine.' >&2
  exit 1
fi
observed_cpuset=5,8
current_slot_layout_matches 1 dagger-engine-slot-2
if current_slot_layout_matches 0 dagger-engine; then
  printf '%s\n' 'Runtime-only preflight accepted different CPUs with the same quota and memory.' >&2
  exit 1
fi
mkdir "$scratch/cgroup"
printf '%s\n' '200000 100000' >"$scratch/cgroup/cpu.max"
printf '%s\n' 4294967296 >"$scratch/cgroup/memory.max"
printf '%s\n' 0 >"$scratch/cgroup/memory.swap.max"
printf '%s\n' 2,4 >"$scratch/cgroup/cpuset.cpus.effective"
slot_limits_match "$scratch/cgroup" 0
printf '%s\n' 3-4 >"$scratch/cgroup/cpuset.cpus.effective"
if slot_limits_match "$scratch/cgroup" 0; then
  printf '%s\n' 'Runtime-only preflight accepted different live CPU IDs with the same quota and memory.' >&2
  exit 1
fi
cpu_ids=(0 2 3 5 8)
printf '%s\n' 2-3 >"$scratch/cgroup/cpuset.cpus.effective"
slot_limits_match "$scratch/cgroup" 0

tailnet_client=client tailnet_suffix=tail.example.net engine_port=1235
head() {
  [[ "$*" == '-c 64 /var/lib/cloud/data/instance-id' ]] || return 2
  printf '%s\n' i-00000000
}
awk() {
  if [[ "${*: -1}" == /etc/buildpool/tailscale-worker.env ]]; then
    command awk "$1" "$2" "$3" "$4" <<'EOF'
BUILDPOOL_TAILSCALE_CLIENT_ID=client
BUILDPOOL_TAILSCALE_DNS_SUFFIX=tail.example.net
BUILDPOOL_TAILSCALE_SLOT_COUNT=1
BUILDPOOL_TAILSCALE_SLOT_PORT=1234
BUILDPOOL_TAILSCALE_ENGINE_PORT=1235
EOF
  else
    command awk "$@"
  fi
}
tailscale() {
  case "$*" in
    'status --json') printf '%s\n' "$identity" ;;
    'serve status --json') printf '%s\n' "$routes" ;;
    *) printf 'Unexpected Tailscale mutation: %s\n' "$*" >&2; return 2 ;;
  esac
}

valid_identity='{"BackendState":"Running","Self":{"DNSName":"buildpool-i-00000000.tail.example.net.","Tags":["tag:buildpool-worker"]}}'
valid_routes='{"Foreground":{"private":{"TCP":{"1234":{"TCPForward":"127.0.0.1:1235"}}},"unrelated":{"Web":{}}}}'
identity=$valid_identity routes=$valid_routes
runtime_reapply_prerequisites
for problem in identity tag inactive missing-forward wrong-forward persistent-forward alias-forward duplicate-forward funnel foreground-funnel; do
  identity=$valid_identity routes=$valid_routes
  case "$problem" in
    identity) identity=$(jq '.Self.DNSName = "other.tail.example.net."' <<<"$identity") ;;
    tag) identity=$(jq '.Self.Tags = ["tag:other"]' <<<"$identity") ;;
    inactive) identity=$(jq '.BackendState = "Stopped"' <<<"$identity") ;;
    missing-forward) routes=$(jq 'del(.Foreground.private.TCP["1234"])' <<<"$routes") ;;
    wrong-forward) routes=$(jq '.Foreground.private.TCP["1234"].TCPForward = "127.0.0.1:1236"' <<<"$routes") ;;
    persistent-forward) routes=$(jq '.TCP["1234"] = {"TCPForward":"127.0.0.1:1235"}' <<<"$routes") ;;
    alias-forward) routes=$(jq '.Foreground.private.TCP["9000"] = {"TCPForward":"localhost:1235"}' <<<"$routes") ;;
    duplicate-forward) routes=$(jq '.Foreground.other = .Foreground.private' <<<"$routes") ;;
    funnel) routes=$(jq '.AllowFunnel["worker:443"] = true' <<<"$routes") ;;
    foreground-funnel) routes=$(jq '.Foreground.unrelated.AllowFunnel["worker:443"] = true' <<<"$routes") ;;
  esac
  if runtime_tailscale_ready; then
    printf 'Runtime-only Tailscale verification accepted %s drift.\n' "$problem" >&2
    exit 1
  fi
done

identity=$valid_identity slot_count=2 slot_port=1234 engine_port=1298
routes='{"Foreground":{"slot-one":{"TCP":{"1234":{"TCPForward":"127.0.0.1:1298"}}},"slot-two":{"TCP":{"1235":{"TCPForward":"127.0.0.1:1299"}}}}}'
runtime_tailscale_ready
routes=$(jq '.Foreground["slot-two"].TCP["1235"].TCPForward = "127.0.0.1:1298"' <<<"$routes")
if runtime_tailscale_ready; then
  printf '%s\n' 'Runtime-only Tailscale verification accepted a cross-slot forward.' >&2
  exit 1
fi
