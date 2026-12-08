#!/usr/bin/env bash
# run.sh TAG SCENARIO [VAR=VALUE ...]: one load-benchmark run of the arkiv engine
# on a dedicated loop device (an ext4 image under $WORK; needs sudo for losetup
# and mount), with the store's statistics log and a 1 s sampler of the
# device's counters. Output in $WORK/runs/TAG. NOLOOP=1 runs on $WORK directly.
# Runs the benchmark binary $BIN the way
# conformance/golem-db/ci.sh bench does under BENCH_MEMORY_MAX=8G: in an 8 GiB
# memory scope without swap, object cache 256 MiB (1/32 of the cap).
# TRACE=1 also writes the store's object-lifetime trace to $OUT/objects.trace
# (ARKIV_STATE_OBJECT_TRACE: `I locator bytes height` per stored object,
# `D locator height` per deleted one), the input of lifetime.py, segsim.py and
# leafsim.py; it costs a write per object.
set -euo pipefail
TAG="$1"; SCEN="$2"; shift 2
W="${WORK:?set WORK to a scratch directory on the disk to measure}"
BIN="${BIN:?set BIN to the golemdb-bench binary (conformance/golem-db/ci.sh bench-build)}"
[ -f "$SCEN" ] || SCEN="$(cd "$(dirname "$0")/../.." && pwd)/conformance/golem-db/scenarios-scaled/$SCEN.toml"
OUT="$W/runs/$TAG"
IMG="$W/img-$TAG.ext4"
MNT="$W/mnt-$TAG"
SIZE="${IMG_SIZE:-24G}"
rm -rf "$OUT"; mkdir -p "$OUT" "$MNT"
if [ -n "${NOLOOP:-}" ]; then
  # Directly on the machine's file system (no device counts).
  echo none > "$OUT/device"
  cleanup() { rm -rf "$MNT"; }
  trap cleanup EXIT
  NAME=
else
truncate -s "$SIZE" "$IMG"
mkfs.ext4 -q -F "$IMG"
DEV=$(sudo losetup -f --show "$IMG")
NAME=$(basename "$DEV")
sudo mount "$DEV" "$MNT"
sudo chown ubuntu:ubuntu "$MNT"
echo "$DEV" > "$OUT/device"
cleanup() {
  [ -n "${SAMPLER:-}" ] && kill "$SAMPLER" 2>/dev/null || true
  sync
  sudo umount "$MNT" || true
  sudo losetup -d "$DEV" || true
  rm -f "$IMG"
  rmdir "$MNT" 2>/dev/null || true
}
trap cleanup EXIT
( while true; do echo "$(date +%s.%N) $(cat /sys/block/$NAME/stat)"; sleep 1; done ) > "$OUT/device.log" &
SAMPLER=$!
fi
date +%s.%N > "$OUT/start"
echo "$BIN $(sha256sum "$BIN" | cut -c1-16) $SCEN" > "$OUT/binary"
TRACE_ENV=()
[ -n "${TRACE:-}" ] && TRACE_ENV=(ARKIV_STATE_OBJECT_TRACE="$OUT/objects.trace")
systemd-run --user --scope --quiet -p MemoryMax=8G -p MemorySwapMax=0 \
  env "$@" "${TRACE_ENV[@]}" ARKIV_OBJECT_CACHE_MIB=256 GOLEMDB_BACKEND=arkiv \
  ARKIV_STATS_LOG="$OUT/stats.log" ARKIV_STATS_EVERY="${STATS_EVERY:-1000}" \
  "$BIN" "$SCEN" --out "$OUT/bench" --db-dir "$MNT/db" > "$OUT/run.log" 2>&1 || echo "FAILED $?" >> "$OUT/run.log"
date +%s.%N > "$OUT/end"
sync; sleep 2
[ -n "$NAME" ] && echo "$(date +%s.%N) $(cat /sys/block/$NAME/stat)" >> "$OUT/device.log"
du -sb "$MNT/db" > "$OUT/du" || true
ls -la "$MNT/db" > "$OUT/ls" || true
echo "$*" > "$OUT/env"
