#!/bin/bash
# Penumbra node on a Rotko Debian VM.
# Size: 2 shared vCPU, 16 GB RAM, 500 GB disk (25 GB base + 475 GB extra), IPv4.
# Drop this on the server after SSH comes up. It does not spend ZEC.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl jq lz4 tar
install -d -m 0755 /data/penumbra /data/logs
cat >/etc/oline-rotko-preset <<'EOF'
preset=penumbra-node
vcpu=2
ram_gb=16
disk_gb=500
os=debian
EOF
echo "penumbra-node preset ready under /data/penumbra"
echo "set SNAPSHOT_URL and install pd + cometbft before opening P2P"
