#!/usr/bin/env bash
# main-chain-prefill.sh: the main chain's prefill rebuilt with this tree's
# store (format 3: objects in write order, collected by dead lists), and a
# producer on it under the imitated traffic of 2026-11-30, measured as in the
# rehearsal of that day (~/scx1332/l3-rehearsal, docs/state-write-volume.md,
# "State layout 3 at Kenobi's size"): tree pages per block and per record.
#
#   WORK=/data/prefill-format3 BIN=target/release/arkiv-proposer \
#     scripts/write-order/main-chain-prefill.sh [build|produce|measure|all]
#
# build    a throwaway proposer key, a base genesis of its own (not a chain:
#          new run ID, the proposer is the throwaway key), and
#          `genesis stream-build` of PREFILL into $WORK/bundle and
#          $WORK/genesis-state;
# produce  starts the producer on it (adopting the prebuilt state; loopback
#          only), in the background, and waits until it serves;
# measure  three phases on the running producer: idle (600 s), mirror-like
#          traffic of one contract a block (1,800 s), ten a block (600 s);
#          each prints blocks, bytes written (/proc/PID/io), the state store's
#          backend bytes, pages (4 KiB) per block and per record created,
#          objects stored and deleted per block, and the mean state commit;
# all      the three in order, then stops the producer.
#
# Inputs, read only: PREFILL (default ~/scx1332/kenobi-snapshot/prefill.bin,
# the main chain's converted Sourcify stream, 45 GB), BASE_CHAIN (default the
# rehearsal's base chain.toml, which admits permanent rows), TEMPLATES (the
# rehearsal's mirror templates) and scripts/soak/mirror.ts (needs bun). Needs
# about 160 GB free under WORK (the 2026-12-02 build of the same stream held a
# 138 GB store) and several hours: stream-build took 5 h 38 min on 2026-12-02.
# Every key it uses is generated here; it never reads a real key. Nothing is
# deleted at the end: remove $WORK when done.
set -euo pipefail
STEP="${1:-all}"
W="${WORK:?set WORK to a scratch directory with about 160 GB free}"
BIN="${BIN:?set BIN to an arkiv-proposer built from this tree (cargo build --release -p arkiv-node)}"
PREFILL="${PREFILL:-$HOME/scx1332/kenobi-snapshot/prefill.bin}"
BASE_CHAIN="${BASE_CHAIN:-$HOME/scx1332/l3-rehearsal/base/chain.toml}"
TEMPLATES="${TEMPLATES:-$HOME/scx1332/l3-rehearsal/load/templates.json}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
LISTEN=127.0.0.1:9540 PRIVATE=127.0.0.1:9541 METRICS=127.0.0.1:9640
URL=http://$LISTEN MET=http://$METRICS/metrics
mkdir -p "$W"
log() { echo "$(date -u +%FT%TZ) $*" | tee -a "$W/steps.log"; }

build() {
  [ -e "$W/genesis-state" ] && { log "build: $W/genesis-state exists; skipping"; return; }
  mkdir -p "$W/keys" "$W/base"
  [ -f "$W/keys/proposer.key" ] || "$BIN" keygen --out "$W/keys/proposer.key" > "$W/keys/proposer.address"
  local proposer; proposer=$(tr -d '[:space:]' < "$W/keys/proposer.address")
  # The rehearsal's base with the throwaway proposer and a run ID of its own.
  sed -e "s/^name = .*/name = \"Store format 3 prefill measurement $(date -u +%F) (not a chain)\"/" \
      -e "s/^run_id = .*/run_id = \"0x00000000000000000000f3f3$(date -u +%m%d%H%M)\"/" \
      -e "/^label = \"proposer\"/{n;s/^address = .*/address = \"$proposer\"/}" \
      "$BASE_CHAIN" > "$W/base/chain.toml"
  grep -q "$proposer" "$W/base/chain.toml" || { log "build: proposer not placed in chain.toml"; exit 1; }
  "$BIN" genesis lock "$W/base/chain.toml" > "$W/base/lock.json"
  "$BIN" genesis build "$W/base/chain.toml" --out "$W/base/bundle" --locked > "$W/base/build.json"
  log "build: stream-build start ($PREFILL)"
  ARKIV_PREFILL_RESERVE_GIB=80 /usr/bin/time -v "$BIN" genesis stream-build "$W/base/bundle/genesis.bin" \
    --prefill "$PREFILL" --out "$W/bundle" --sponsor "$proposer" --state-out "$W/genesis-state" \
    > "$W/stream-build.log" 2>&1 || { log "build: stream-build FAILED"; exit 1; }
  log "build: stream-build done; $(du -sb "$W/genesis-state" | cut -f1) bytes of state"
}

produce() {
  if [ -f "$W/producer.pid" ] && kill -0 "$(cat "$W/producer.pid")" 2>/dev/null; then
    log "produce: running as $(cat "$W/producer.pid")"; return
  fi
  [ -f "$W/keys/token" ] || head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$W/keys/token"
  ARKIV_PROPOSER_TOKEN=$(cat "$W/keys/token") nohup "$BIN" producer --bundle "$W/bundle" \
    --prebuilt-state "$W/genesis-state" --run-dir "$W/run" --key-file "$W/keys/proposer.key" \
    --listen $LISTEN --private-listen $PRIVATE --metrics-listen $METRICS --start running \
    --state-retention 256 --body-retention archive >> "$W/producer.log" 2>&1 &
  echo $! > "$W/producer.pid"
  log "produce: pid $(cat "$W/producer.pid"), adopting the prebuilt state"
  until curl -sf -m 5 "$URL/signed/v1/status" > /dev/null; do
    kill -0 "$(cat "$W/producer.pid")" || { log "produce: the producer exited"; tail -5 "$W/producer.log"; exit 1; }
    sleep 10
  done
  log "produce: serving at $URL"
}

# One sample: epoch height io_write state_backend_write objects_written deleted
#             state_commits state_commit_seconds file_bytes
sample() {
  local pid m; pid=$(cat "$W/producer.pid"); m=$(mktemp)
  curl -s -m 10 "$MET" > "$m"
  local metric='{s=0} index($1,M)==1{s+=$2} END{printf "%.0f", s}'
  echo "$(date +%s.%N | cut -c1-14)" \
    "$(curl -s -m 30 "$URL/signed/v1/status" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["head"]["height"])')" \
    "$(awk '/^write_bytes/{print $2}' /proc/"$pid"/io)" \
    "$(awk -v M='rogue_one_db_backend_write_bytes_total{database="state"}' "$metric" "$m")" \
    "$(awk -v M='rogue_one_db_objects_written_total{database="state"' "$metric" "$m")" \
    "$(awk -v M='rogue_one_state_gc_deleted_total{database="state"}' "$metric" "$m")" \
    "$(awk -v M='rogue_one_db_operation_duration_seconds_count{database="state",layer="store",operation="commit"}' "$metric" "$m")" \
    "$(awk -v M='rogue_one_db_operation_duration_seconds_sum{database="state",layer="store",operation="commit"}' "$metric" "$m")" \
    "$(stat -c %s "$W/run/node.redb")"
  rm -f "$m"
}

report() { # NAME S0 S1 RECORDS
  python3 -I - "$@" <<'PY'
import sys
name, a, b, records = sys.argv[1], sys.argv[2].split(), sys.argv[3].split(), int(sys.argv[4] or 0)
a = list(map(float, a)); b = list(map(float, b))
d = [y - x for x, y in zip(a, b)]
blocks = max(d[1], 1)
pages = d[3] / 4096
print(f"{name}: blocks={d[1]:.0f} seconds={d[0]:.0f} records={records} "
      f"io_written_mib={d[2] / 2**20:.0f} state_backend_mib={d[3] / 2**20:.0f} "
      f"pages_per_block={pages / blocks:.1f} pages_per_record={pages / records if records else float('nan'):.1f} "
      f"objects_per_block={d[4] / blocks:.1f} deleted_per_block={d[5] / blocks:.1f} "
      f"state_commit_ms={1000 * d[7] / max(d[6], 1):.1f} file_gib_end={b[8] / 2**30:.2f}")
PY
}

phase() { # NAME PER_BLOCK SECONDS (PER_BLOCK 0: no load)
  local name=$1 per=$2 secs=$3 s0 s1 records=0
  if [ "$per" -gt 0 ]; then
    (cd "$REPO/scripts/soak" && RPC_URL=$URL PRIVATE_KEY=$(cat "$W/keys/proposer.key") \
      TEMPLATE_FILE="$TEMPLATES" PER_BLOCK=$per DURATION_S=$((secs + 30)) \
      "$HOME/.bun/bin/bun" mirror.ts write) > "$W/load-$name.log" 2>&1 &
    sleep 15
  fi
  s0=$(sample); sleep "$secs"; s1=$(sample)
  wait
  [ "$per" -gt 0 ] && records=$(grep -o '"records":[0-9]*' "$W/load-$name.log" | tail -1 | cut -d: -f2)
  echo "$name s0: $s0" >> "$W/samples.log"; echo "$name s1: $s1" >> "$W/samples.log"
  report "$name" "$s0" "$s1" "${records:-0}" | tee -a "$W/phases.log"
}

measure() {
  phase idle 0 600
  phase mirror1 1 1800
  phase mirror10 10 600
}

stop() {
  [ -f "$W/producer.pid" ] || return 0
  kill "$(cat "$W/producer.pid")" 2>/dev/null || true
  while kill -0 "$(cat "$W/producer.pid")" 2>/dev/null; do sleep 2; done
  rm -f "$W/producer.pid"
  log "stopped the producer"
}

case "$STEP" in
build) build ;;
produce) produce ;;
measure) measure ;;
stop) stop ;;
all) build; produce; measure; stop ;;
*) echo "usage: main-chain-prefill.sh build|produce|measure|stop|all" >&2; exit 2 ;;
esac
