#!/bin/bash
# rustdog#224 (RAI-1204): prove the explicit IPv6 profile works through the
# formal CLI — an authenticated, non-empty upload whose data path is selected
# on an IPv6 socket, with byte-for-byte SHA-256 agreement at both ends.
#
# Topology: one unprivileged user+network+mount namespace holding both ends.
#
#   fd00:9::1  client
#   fd00:9::2  rendezvous + relay + daemon
#
# Both ULA addresses are local to that namespace, so the kernel routes between
# them over `local ... dev lo` and no packet crosses a link. The harness prints
# the real `ip -6 route get` reading and labels the tier from it, so this run is
# the loopback tier — it is NOT two-machine traffic and NOT cross-network
# evidence. The hotspot / native-IPv6 field site named in rustdog#224 stays
# unproven here and is recorded as such.
#
# What it does establish, and what the ticket asks for at this tier: the formal
# CLI completes an authenticated 65,536-byte upload between two processes on
# explicitly configured IPv6 sockets, the selected data path reports direct on
# the fd00:9:: tuple at both ends, and the landed file matches in length and
# SHA-256.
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
# <scratch-dir> defaults to a fresh `mktemp -d` and must be outside the tracked
# tree: each run creates its own brand-new private subdirectory there and never
# clears or follows anything the caller already had. The harness writes
# throwaway Ed25519 identities and a self-signed relay key into that
# subdirectory, so a scratch inside the repo is one careless `git add` away from
# committing key material.
#
# The run itself has no injection switch. It scores this upload's own facts first:
# a run whose file is missing or whose SHA is wrong is reported as the real failure
# it is. Only past a clean baseline does it perturb one field of a COPY of the same
# observation and re-run the same check, which is how the checks are shown to tell
# those cases apart. `iroh_v6_bulk.py --score-only` exercises that scoring offline.
set -euo pipefail

BIN=${1:?usage: iroh_v6_bulk.sh <rdog-binary> [scratch-dir] [--negative sha|path]}
shift

# The scratch dir is optional, so the next word may already be a flag. Treat
# anything starting with `-` as "no scratch given" and mint one, instead of
# swallowing the flag as a path — that mismatch is exactly the kind of usage
# drift this harness must not have.
SCRATCH=$(mktemp -d)
if [ $# -gt 0 ] && [ "${1#-}" = "$1" ]; then
    SCRATCH=$1
    shift
fi
DRIVER=$(cd "$(dirname "$0")" && pwd)/iroh_v6_bulk.py

exec unshare --user --net --mount --map-root-user bash -c '
set -euo pipefail
BIN=$1; SCRATCH=$2; DRIVER=$3; shift 3

# A per-run hosts file: a fixed name would let two concurrent runs stack
# entries on each other, and the mount would then hand both of them whichever
# copy won.
HOSTS=$(mktemp)
cp /etc/hosts "$HOSTS"
printf "fd00:9::2 v6relay\nfd00:9::1 v6client\n" >> "$HOSTS"
mount --bind "$HOSTS" /etc/hosts

ip link set lo up
# Both addresses live in this namespace, so the kernel keeps them local. The
# veth pair is only a place to hold them; nothing is claimed to cross it.
ip link add va type veth peer name vb
ip addr add fd00:9::1/64 dev va nodad
ip addr add fd00:9::2/64 dev vb nodad
ip link set va up
ip link set vb up

echo "topology: client=fd00:9::1 relay+daemon=fd00:9::2, both local to this namespace"
echo "topology: $(ip -6 route get fd00:9::2)"
ping -6 -c1 -W2 fd00:9::2 >/dev/null || { echo "addresses are not reachable"; exit 1; }

python3 "$DRIVER" "$BIN" "$SCRATCH" "$@"
' _ "$BIN" "$SCRATCH" "$DRIVER" "$@"
