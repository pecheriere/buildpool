#!/usr/bin/env bash
# Buildpool worker bootstrap: EC2 user data, and safe to reapply over SSM on an
# idle worker that is out of the controller config (see DESIGN.md, "Job
# isolation on workers"). Ubuntu 24.04 only: `destroy table` needs nft 1.0.8+.
set -Eeuo pipefail

# A failed apply must not leave an engine running on a half-applied worker.
# The trap never aborts itself, so a failing cleanup step does not hide the
# original exit status.
cleanup_on_failure() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    set +e
    docker rm -f dagger-engine || systemctl stop docker.socket docker.service
  fi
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

# br_netfilter makes bridged job-to-job frames pass through the forward chain.
# Where it is loaded, phase 1 needs the accept below to keep them working;
# without it the policy drop keeps them closed.
job_to_job_rule=''
if [ -d /sys/module/br_netfilter ]; then
  job_to_job_rule='iifname "dagger0" oifname "dagger0" accept'
fi

cat >/etc/buildpool/buildpool.nft <<EOF
destroy table inet buildpool

table inet buildpool {
  chain input {
    type filter hook input priority filter - 10;
    iifname "dagger0" ct state established,related accept
    iifname "dagger0" meta l4proto { tcp, udp } th dport 53 accept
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
    ${job_to_job_rule}
  }

  chain loopback {
    type filter hook prerouting priority raw;
    iifname != "lo" ip daddr 127.0.0.0/8 counter drop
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
apt_retry apt-get update -qq
apt_retry apt-get install -y -qq docker.io nftables
systemctl enable --now snap.amazon-ssm-agent.amazon-ssm-agent.service

# 3. Load the firewall before Docker. `enable --now` would load nothing on a
# reapply, because the oneshot unit stays active, so restart it.
nft -c -f /etc/buildpool/buildpool.nft
systemctl daemon-reload
systemctl enable buildpool-firewall
systemctl restart buildpool-firewall
sysctl --system >/dev/null
systemctl restart systemd-resolved
systemctl restart docker

# 4. Replace the engine, keeping its cache volume.
if docker container inspect dagger-engine >/dev/null 2>&1; then
  docker rm -f dagger-engine
fi
docker run -d --name dagger-engine --privileged --network host \
  --restart unless-stopped -v dagger-engine-cache:/var/lib/dagger \
  "$ENGINE_IMAGE" \
  --addr tcp://127.0.0.1:1234 --network-name dagger --network-cidr 10.87.0.0/16
