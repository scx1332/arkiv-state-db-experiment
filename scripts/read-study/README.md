# Read study tools

The tools behind `docs/read-study.md`: a read-only query load for a node
holding the Sourcify v4 dataset, the aggregation of the node's read trace
(`docs/read-trace.md`), and a differential check of two builds on one chain.
They send no transaction and use no key. Python 3 standard library only; run
them with `python3 -I`.

| file | what it does |
|---|---|
| `build_params.py BUNDLE OUT.json [PART_STEP]` | samples real attribute values and their frequencies from the Sourcify v4 genesis bundle, for the load and the check |
| `load.py` | the load: user actions by class (`ACTIONS` and their weights), zipf or uniform value choice, a rate cap in actions per second, a fixed seed; one line per HTTP call in its log, one summary line per phase on stdout |
| `analyze.py` | assigns each trace line to a phase (by time, from the schedule's log) and a query shape, and sums per (configuration, phase, shape) what was read; optional LRU replays of the listed reads (`--no-lru` skips them) |
| `report.py`, `compare.py`, `compact.py`, `classes.py` | tables from `analyze.py`'s output: one configuration in detail, configurations side by side, a compact per-shape comparison of one phase, and the single-class phases side by side |
| `diffcheck.py NODE_URL REFERENCE_URL PARAMS.json` | the same pages, counts and entity reads at one block on two nodes; answers must be equal |
| `sysmon.sh` | a line of memory, I/O and page-cache state of the node's container every few seconds |
| `evict.py FILE` | drops one file's clean pages from the kernel page cache, to start a configuration cold |

## A schedule

`analyze.py` reads the phases from a log with these two lines per phase (UTC
time first), where `C` names the configuration and the trace file is
`reads-C.jsonl` or `reads-C.jsonl.zst`:

    2026-12-02T22:17:01Z phase C.mixed-zipf: 2700 s, concurrency 8, rate 50, zipf
    2026-12-02T23:02:03Z phase C.mixed-zipf done: {...}

One configuration of the study was:

1. start the node with `--read-trace reads-C.jsonl --read-trace-events 512`
   (and `ARKIV_STATE_NODE_CACHE_MIB` / `ARKIV_STATE_PAGE_CACHE_MIB` for the
   cache sizes under test; the node now also takes them as
   `--state-node-cache-mib` / `--state-page-cache-mib`, which win over the
   variables), wait until it follows the producer, drop the state file
   from the page cache (`evict.py`);
2. `load.py --phase mixed-zipf --duration 1800 --concurrency 8 --rate 50
   --popularity zipf --seed N`, then the same with `--popularity uniform`;
3. every class alone for 120 s (`--concurrency 1 --rate 20 --popularity
   uniform --mix CLASS=1`);
4. stop the node, compress the trace (`zstd`).

A throughput sweep is `--rate 0` (as fast as possible) at concurrency 1, 4,
16 and 32 after a warm-up, with `--read-trace-events 0` (totals only).

Then:

    python3 -I analyze.py --no-lru --orchestrator schedule.log --out analysis.json reads-*.jsonl.zst
    python3 -I compare.py analysis.json phases
    python3 -I compact.py analysis.json mixed-zipf A,G 30
    python3 -I compare.py analysis.json maps A.mixed-zipf
    python3 -I classes.py analysis.json A,G

A CPU profile of the node under load needs an unstripped binary (the image's
`Dockerfile` strips it): `perf record -F 499 -p PID -- sleep 20`, then `perf
report --no-children --sort dso,symbol`.
