#!/bin/bash
# sysmon.sh OUT CONTAINER STATE_FILE DISK [SECONDS]: every SECONDS (default 15)
# one line of system state about a node running in the docker container
# CONTAINER: time, node pid, RssAnon and RssFile in kB, the node's io
# read_bytes and write_bytes, MemAvailable and Cached in kB, sectors read and
# written on the block device DISK (a name from /proc/diskstats), and the
# bytes of STATE_FILE (the node's node.redb) resident in the page cache
# (every 8th sample; fincore walks the whole file), "-" otherwise.
out=$1; container=$2; state=$3; disk_name=$4; every=${5:-15}; n=0
while :; do
  pid=$(sudo -n docker inspect -f '{{.State.Pid}}' "$container" 2>/dev/null || echo 0)
  rss=$(sudo -n awk '/^RssAnon|^RssFile/ {printf "%s ", $2}' "/proc/$pid/status" 2>/dev/null)
  io=$(sudo -n awk '/^read_bytes|^write_bytes/ {printf "%s ", $2}' "/proc/$pid/io" 2>/dev/null)
  mem=$(awk '/^MemAvailable|^Cached/ {printf "%s ", $2}' /proc/meminfo)
  disk=$(awk -v d="$disk_name" '$3==d {print $6, $10}' /proc/diskstats)
  cached=-
  if [ $((n % 8)) -eq 0 ]; then cached=$(fincore -b -n -o RES "$state" 2>/dev/null | tr -d ' '); fi
  echo "$(date -u +%FT%TZ) $pid $rss$io$mem$disk $cached" >> "$out"
  n=$((n + 1)); sleep "$every"
done
