#!/bin/bash
# sandbox.sh SCRATCH CMD... : run CMD as liora inside the private network
# namespace pqemp-firod (lo + a multicast dummy d0, no route out of the box),
# in a capped transient system unit, under bwrap with tmpfs over every live
# pile, key, app and Orient path and over /run/user/1000 (so no session bus).
# Environment is rebuilt from nothing: no TRIBLESPACE_*, PILE or PERSONA.
set -eu
NS=${PQEMP_NETNS:-pqemp-firod}
S=${1:?scratch dir}; shift
[ -e "/run/netns/$NS" ] || { echo "sandbox: netns $NS missing (sudo ip netns add $NS; see README)" >&2; exit 2; }
case $S in /home/liora/lanes/*) ;; *) echo "sandbox: scratch must be under /home/liora/lanes" >&2; exit 2 ;; esac
UNIT=pqemp-$(date +%s)-$$
LOG=${PQEMP_SUDO_LOG:-/home/liora/lanes/pq-employee-upgrade-20261208/receipts/sudo.log}
echo "$(date -u +%FT%TZ)  sudo -n systemd-run --unit $UNIT (netns $NS, uid liora) $*" >> "$LOG"
exec sudo -n systemd-run --quiet --wait --pipe --collect --unit "$UNIT" \
  --uid=liora --gid=liora \
  -p NetworkNamespacePath=/run/netns/$NS -p MemoryMax=${PQEMP_MEMORY_MAX:-12G} -p MemorySwapMax=0 \
  -p RuntimeMaxSec=${PQEMP_RUNTIME_MAX:-3600} -p Nice=10 \
  /usr/bin/bwrap --die-with-parent --bind / / --dev /dev --proc /proc \
    --tmpfs /home/liora/liora --tmpfs /home/liora/.local/share/erlkonig \
    --tmpfs /home/liora/.local/share/triblespace --tmpfs /home/liora/.local/state/orient \
    --tmpfs /home/liora/.config/triblespace --tmpfs /run/user/1000 \
    -- /usr/bin/env -i PATH=/usr/bin:/bin LANG=C.UTF-8 HOME="$S" TMPDIR="$S" \
       PQEMP_SCRATCH="$S" "$@"
