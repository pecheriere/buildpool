#!/usr/bin/env bash
# Buildpool worker bootstrap: EC2 user data, and safe to reapply over SSM on an
# idle worker that is out of the controller config (see DESIGN.md, "Job
# isolation on workers"). Ubuntu 24.04 only: `destroy table` needs nft 1.0.8+ and kernel 6.3+.
set -Eeuo pipefail

EGRESS_TAG='v0.2.1'
EGRESS_SHA256='eb7042dda442106aae8f7d7b14352893a4efe55d640f728e28a03baa7bee4543'
if [[ ! "$EGRESS_SHA256" =~ ^[0-9a-f]{64}$ ]]; then
  echo 'the worker needs a verified egress release digest' >&2
  exit 1
fi
: "${BUILDPOOL_EGRESS_PUBLIC_KEY:?set the controller Ed25519 public key in PEM format}"

# A failed apply must not leave an engine running on a half-applied worker.
# The trap never aborts itself, so a failing cleanup step does not hide the
# original exit status.
egress_download=
cleanup_on_failure() {
  local status=$?
  set +e
  if [ -n "$egress_download" ]; then
    rm -f -- "$egress_download"
  fi
  if [ "$status" -ne 0 ]; then
    systemctl stop buildpool-egress.service
    docker rm -f dagger-engine || systemctl stop docker.socket docker.service
  fi
  return "$status"
}
trap cleanup_on_failure EXIT

umask 022

ENGINE_IMAGE='registry.dagger.io/engine:v0.21.12@sha256:b4a1a7b7b663e0da98d7f4c675762d40d78d7e507a5756c4f1015a0e1dd6380a'

# 1. The user and every file, before any package install: apt starts Docker as
# soon as it installs it, and Docker must find the firewall requirement then.
# The nftables file needs the user when it loads.
if ! id buildpool-egress >/dev/null 2>&1; then
  useradd --system --no-create-home --shell /usr/sbin/nologin buildpool-egress
fi

install -d -m 0755 /etc/buildpool /etc/docker /etc/systemd/resolved.conf.d \
  /etc/systemd/system/docker.service.d /etc/sysctl.d

printf '%s\n' "$BUILDPOOL_EGRESS_PUBLIC_KEY" >/etc/buildpool/egress.pub

resolver_file=/run/systemd/resolve/resolv.conf
resolvers_v4=$(awk '$1 == "nameserver" && $2 ~ /^[0-9.]+$/ {
  printf "%s%s", sep, $2; sep=", "
}' "$resolver_file")
resolvers_v6=$(awk '$1 == "nameserver" && $2 ~ /:/ && $2 ~ /^[0-9a-fA-F:.]+$/ {
  printf "%s%s", sep, $2; sep=", "
}' "$resolver_file")
if [ -z "$resolvers_v4$resolvers_v6" ]; then
  echo "no IP nameservers found in $resolver_file" >&2
  exit 1
fi

resolver_rules() {
  if [ -n "$resolvers_v4" ]; then
    printf '    ip daddr { %s } meta l4proto { tcp, udp } th dport 53 accept\n' "$resolvers_v4"
  fi
  if [ -n "$resolvers_v6" ]; then
    printf '    ip6 daddr { %s } meta l4proto { tcp, udp } th dport 53 accept\n' "$resolvers_v6"
  fi
}

cat >/etc/buildpool/buildpool.nft <<EOF
destroy table inet buildpool

table inet buildpool {
  chain input {
    type filter hook input priority filter - 10;
    iifname "dagger0" ct state established,related accept
    iifname "dagger0" meta l4proto { tcp, udp } th dport 53 accept
    iifname "dagger0" ip daddr 10.87.0.1 tcp dport 3128 accept
    iifname "dagger0" counter reject with icmpx admin-prohibited
  }

  chain forward {
    type filter hook forward priority filter - 10; policy drop;
    iifname "dagger0" ip daddr 169.254.169.254 counter reject with icmpx admin-prohibited
    iifname "dagger0" ip6 daddr fd00:ec2::254 counter reject with icmpx admin-prohibited
    iifname "dagger0" ip daddr 100.64.0.0/10 counter reject with icmpx admin-prohibited
    iifname "dagger0" oifname "tailscale0" counter reject with icmpx admin-prohibited
    iifname "dagger0" ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 } ip daddr != 10.87.0.0/16 counter reject with icmpx admin-prohibited
    ct state established,related accept
    iifname "dagger0" oifname != "dagger0" accept
    # If br_netfilter is loaded, allow bridged job-to-job frames in this chain
    # until full job isolation is enabled. Otherwise this rule matches only
    # hairpinned traffic, which the bridge already passes.
    iifname "dagger0" oifname "dagger0" accept
  }

  chain loopback {
    type filter hook prerouting priority raw;
    iifname != "lo" ip daddr 127.0.0.0/8 counter drop
  }

  chain output {
    type filter hook output priority filter - 10;
    meta skuid "buildpool-egress" jump egress_output
  }

  chain egress_output {
    ct state established,related accept
$(resolver_rules)
    oifname "tailscale0" counter reject with icmpx admin-prohibited
    ip daddr { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16 } counter reject with icmpx admin-prohibited
    ip6 daddr { ::/128, ::1/128, fc00::/7, fe80::/10 } counter reject with icmpx admin-prohibited
  }
}
EOF

cat >/etc/systemd/system/buildpool-firewall.service <<'EOF'
[Unit]
Description=Buildpool worker firewall
Before=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/nft -f /etc/buildpool/buildpool.nft

[Install]
WantedBy=multi-user.target
EOF

cat >/etc/systemd/system/docker.service.d/buildpool.conf <<'EOF'
[Unit]
Requires=buildpool-firewall.service
After=buildpool-firewall.service
EOF

cat >/etc/systemd/system/buildpool-egress.service <<'EOF'
[Unit]
Description=Buildpool job egress proxy
Requires=docker.service buildpool-firewall.service
After=docker.service buildpool-firewall.service
PartOf=docker.service
StartLimitIntervalSec=0

[Service]
Type=exec
User=buildpool-egress
ExecStart=/usr/local/bin/buildpool-egress serve --listen 10.87.0.1:3128 --public-key /etc/buildpool/egress.pub
Restart=on-failure
RestartSec=1s
NoNewPrivileges=yes
ProtectSystem=strict
PrivateTmp=yes
CapabilityBoundingSet=

[Install]
WantedBy=multi-user.target
EOF

cat >/etc/docker/daemon.json <<'EOF'
{"iptables": false, "ip6tables": false, "bridge": "none"}
EOF

# The engine's dnsmasq binds the wildcard :53 in the host namespace, so
# systemd-resolved's stub listener has to go.
cat >/etc/systemd/resolved.conf.d/buildpool.conf <<'EOF'
[Resolve]
DNSStubListener=no
EOF
ln -sf /run/systemd/resolve/resolv.conf /etc/resolv.conf

# Docker no longer sets this once its iptables handling is off.
cat >/etc/sysctl.d/90-buildpool.conf <<'EOF'
net.ipv4.ip_forward=1
EOF

# 2. Packages and the SSM agent.
export DEBIAN_FRONTEND=noninteractive
apt_retry() {
  local attempt
  for attempt in 1 2 3 4 5; do
    if "$@"; then
      return 0
    fi
    sleep $((attempt * 5))
  done
  return 1
}
apt_retry apt-get -o DPkg::Lock::Timeout=300 update -qq
apt_retry apt-get -o DPkg::Lock::Timeout=300 install -y -qq curl docker.io nftables
systemctl enable --now snap.amazon-ssm-agent.amazon-ssm-agent.service

egress_download=$(mktemp /usr/local/bin/.buildpool-egress.XXXXXX)
curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
  --retry 3 --max-time 120 --output "$egress_download" \
  "https://github.com/pecheriere/buildpool/releases/download/$EGRESS_TAG/buildpool-egress-linux-amd64"
printf '%s  %s\n' "$EGRESS_SHA256" "$egress_download" | sha256sum --check --status
chmod 0755 "$egress_download"
mv -f "$egress_download" /usr/local/bin/buildpool-egress
egress_download=

# 3. Load the firewall before Docker. `enable --now` would load nothing on a
# reapply, because the oneshot unit stays active, so restart it.
nft -c -f /etc/buildpool/buildpool.nft
systemctl daemon-reload
systemctl enable buildpool-firewall
systemctl restart buildpool-firewall
sysctl --system >/dev/null
systemctl restart systemd-resolved
# A controlled reapply can follow a recent Docker start or rollback.
systemctl reset-failed docker.service docker.socket
systemctl restart docker

# 4. Replace the engine, keeping its cache volume.
if docker container inspect dagger-engine >/dev/null 2>&1; then
  docker rm -f dagger-engine
fi
docker run -d --name dagger-engine --privileged --network host \
  --restart unless-stopped -v dagger-engine-cache:/var/lib/dagger \
  "$ENGINE_IMAGE" \
  --addr tcp://127.0.0.1:1234 --network-name dagger --network-cidr 10.87.0.0/16

# Docker brings up the bridge as the engine starts. The service retries its
# bind after reboot, and a bootstrap checks that the proxy is listening.
systemctl enable buildpool-egress.service
systemctl restart buildpool-egress.service
curl --fail --silent --show-error --noproxy '*' --retry 12 --retry-all-errors \
  --retry-delay 1 --max-time 2 http://10.87.0.1:3128/attest >/dev/null
