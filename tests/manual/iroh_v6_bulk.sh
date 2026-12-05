#!/bin/bash
# rustdog#224 (RAI-1204): prove the explicit IPv6 profile works through the
# formal CLI — an authenticated, non-empty upload whose data path is selected
# on an IPv6 socket, with byte-for-byte SHA-256 agreement at both ends.
#
# Topology inside one unprivileged user+network+mount namespace:
#
#   client fd00:9::1 <--- veth pair ---> fd00:9::2: rendezvous + relay + daemon
#
# Both ends live on the same ULA /64, so UDP between them is real IPv6 traffic
# on a veth wire — no loopback, no relay. The daemon binds ONLY the fd00:9::2
# socket, so a successful `path_class=direct` upload whose `direct_addr` is an
# fd00:9:: tuple cannot have been carried by anything but IPv6.
#
# This is an isolated single-host ULA topology: it proves the transport and the
# CLI handle explicit IPv6 end to end. It is NOT cross-network evidence: the
# hotspot/native-IPv6 field site named in rustdog#224 is a separate checklist
# item and stays unproven here (recorded as such, per the issue).
#
# Why `v6relay` is a hostname, not a literal: on the pinned iroh-relay version
# this build uses, the TLS dial rejects a relay URL written as a bare IPv6
# literal (`Invalid TLS servername`) while the same relay reached by a hostname
# with a matching certificate works. Recorded as an observation of this version
# and this profile shape; the root cause is not judged here, and no broader
# conclusion is drawn about IPv6 relays in general.
#
# Usage: tests/manual/iroh_v6_bulk.sh <rdog-binary> [scratch-dir]
#
# <scratch-dir> defaults to a fresh `mktemp -d` and may be any directory outside
# the tracked tree: each run creates its own brand-new private subdirectory
# there and never clears or follows anything the caller already had. The
# harness writes throwaway Ed25519 identities and a self-signed relay key into
# that subdirectory, so a scratch inside the repo is one careless `git add` away
# from committing key material.
set -euo pipefail

BIN=$1
SCRATCH=${2:-$(mktemp -d)}
DRIVER=$(cd "$(dirname "$0")" && pwd)/iroh_v6_bulk.py

exec unshare --user --net --mount --map-root-user bash -c '
set -euo pipefail
BIN=$1; SCRATCH=$2; DRIVER=$3

# A per-run hosts file: a fixed name would let two concurrent runs stack
# entries on each other, and the mount would then hand both of them whichever
# copy won.
HOSTS=$(mktemp)
cp /etc/hosts "$HOSTS"
printf "fd00:9::2 v6relay\nfd00:9::1 v6client\n" >> "$HOSTS"
mount --bind "$HOSTS" /etc/hosts

ip link set lo up
ip link add va type veth peer name vb
ip addr add fd00:9::1/64 dev va nodad
ip addr add fd00:9::2/64 dev vb nodad
ip link set va up
ip link set vb up

echo "topology: client=fd00:9::1 relay+daemon=fd00:9::2 (ULA /64, single veth wire)"
ping -6 -c1 -W2 fd00:9::2 >/dev/null || { echo "no IPv6 route across the veth pair"; exit 1; }

python3 "$DRIVER" "$BIN" "$SCRATCH"
' _ "$BIN" "$SCRATCH" "$DRIVER"
