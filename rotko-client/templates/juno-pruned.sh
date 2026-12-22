#!/bin/bash
# Pruned Juno node on a Rotko Debian VM.
# Size: 2 shared vCPU, 16 GB RAM, 500 GB disk (25 GB base + 475 GB extra), IPv4.
# Pruning is "everything": the node keeps state, not history.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl jq lz4 tar
install -d -m 0755 /data/juno /data/logs
cat >/data/juno/app.toml.fragment <<'EOF'
pruning = "everything"
min-retain-blocks = 0
EOF
cat >/etc/oline-rotko-preset <<'EOF'
preset=juno-pruned
vcpu=2
ram_gb=16
disk_gb=500
os=debian
chain=juno-1
pruning=everything
EOF
echo "juno-pruned preset ready under /data/juno"
echo "install junod, write config.toml peers, then start with the pruning fragment"
