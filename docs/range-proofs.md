# Complete index-backed ranges

`range-complete-v1` proves one typed attribute range at one selected
snapshot. It supports inclusive/exclusive lower and upper bounds, or one
unbounded end. At least one bound is required and both ends must have the
same type. Every indexable type is ordered (`TypeTag::is_ordered`: every
type except `Bytes`), in golem-db's attribute order, the bytewise order of
the term bytes: numeric for the integers, decimals and time types, IEEE
total order for the floats, `false < true`, unsigned bytewise for `addr`,
`bytes4/8/16/32` and `key`, and UTF-8 bytewise for `str` (a proper prefix
first, `"" < "a" < "a\0" < "ab"`; see `docs/block-format.md`, "Value types
and order"). A `str` bound is at most the engine's indexed-string limit
(`Limits::indexed_value_len`: 128 bytes by default, at most the 512-byte
ceiling), as for equality. The
signed HTTP adapter (`/signed/v1/query/range/*`) accepts the same types it
resolves for equality requests. Reversed bounds and equal excluded bounds
produce a complete empty result; so does an excluded upper bound of `""`,
which nothing is below. Different types, fields, and missing attributes do
not match. All cells and keys of matching rows are returned in RecordId
order.

The proof walks a term-key interval with the query's own inclusivity (term
keys came with state layout 2, `docs/experimental-prekucki-v1.md`). Within the value run `P =
bytes⁰(name) ‖ tag ‖ 01`, the lower endpoint is `P` (unbounded) or the
bound's term key, included or excluded as requested; the upper endpoint is
`prefix_successor(P)`, excluded (unbounded), or the bound's term key with
its inclusivity. Term keys are prefix-free and preserve value order, so an
excluded endpoint excludes exactly that value; no successor or predecessor
key is computed. The producer and the verifier share the interval and its
pruning rule (`KeyRange::may_hold`), and the response envelope carries the
layout version (3 today; a proof of another layout is refused).

There is **no pagination**: no query limit, offset, cursor or continuation.
An oversized result returns `ProofLimitExceeded` or `BudgetExceeded`; it never
returns a successful truncated result. Default node policy is at most **1,000
distinct matching terms and 1,000 matching rows**, 4096 total posting memberships,
32,768 supplied trie nodes, and `(8 MiB - 4096) / 2` binary proof bytes (to leave
space for the hex-encoded HTTP envelope). Verification work is capped at 512 Mi units and cumulative allocation
reservations at 128 MiB. Full nodes
also apply a 10,000,000-unit proof-serving budget. These conservative caps can
reject large payloads even when their row count is small. Local engine callers
can supply `RangeProofLimits`; caps are admission policy, not query semantics.

### Exploring limits

These defaults are an experimental starting point, not a protocol maximum.
Operators can set `ARKIV_RANGE_MAX_ROWS`, `ARKIV_RANGE_MAX_TERMS`,
`ARKIV_RANGE_MAX_POSTING_IDS`, `ARKIV_RANGE_MAX_NODES`,
`ARKIV_RANGE_MAX_VERIFICATION_WORK`, and `ARKIV_RANGE_MAX_ALLOCATED_BYTES`
on both full and light processes. Values must be positive integers; invalid
values fail requests with `InvalidRangeLimits`. Each process enforces its own
policy. Increasing only the row count may expose another resource limit.
The browser accepts the server's complete result without a second hard-coded
row-count limit. The hosted 8 MiB HTTP envelope, proof-serving budget, and
inspector's separate 1 MiB raw-proof / 8 MiB JSON limits still apply.

Larger proofs, independent of those transport and inspector limits, were
measured directly on the engine: locally on 2026-09-27, one run per case,
optimized build, in-memory records with one numeric attribute and an 8-byte
key (no entity payload). These figures are of state layout 2, which sent
every posting id; layout 3 has not been measured yet:

| Rows | Distinct values | Binary proof bytes | Generate, including internal verification | Verify |
| ---: | ---: | ---: | ---: | ---: |
| 1,000 | 1 | 2,623,658 | 42 ms | 34 ms |
| 1,000 | 1,000 | 2,834,296 | 55 ms | 38 ms |
| 10,000 | 1 | 35,558,529 | 493 ms | 399 ms |
| 10,000 | 10,000 | 37,665,806 | 609 ms | 456 ms |

These are engine measurements, not hosted end-to-end latency or a production
capacity guarantee. Fixtures exclude disk reads, networking, concurrent load,
large payloads and expanded inspection JSON. No maximum engine capacity was
established. At 10,000 rows the current HTTP transport cannot carry these
proofs; repeated per-row authentication paths are a clear size cost to measure
before choosing compression, shared-node multiproofs or larger envelopes.

The full node walks only term-index prefixes intersecting the requested range,
then matching posting sets, then the selected rows and key bindings. It never
scans the row table to select matches. An interval witness opens every hash
child whose encoded-key prefix intersects the bounds, in depth-first key order.
Out-of-range subtrees remain opaque. Empty gaps are authenticated by the same
walk. The verifier rejects missing boundary/interior nodes, extra/reordered
nodes, malformed paths and truncated proofs. It proves each term's entire
posting from the term entry the interval authenticates, whose first eight bytes
are the term's id count: a direct posting (at most seven ids) holds the ids
itself; a chunked one holds its directory's root, and the response carries,
for that term, a complete interval witness of the directory (every chunk
number), whose containers the verifier decodes strictly and whose ids must add
up to the count. It rejects duplicate IDs across terms, authenticates every
selected row and key binding, and checks the row's attribute against its exact
term.

The response, after the envelope (`u32` version 3, kind `3`, snapshot, query
digest, state header) and the catalog path, is the terms interval witness,
then one directory witness per matching term in term order (a count and its
items; empty for a direct posting), then the rows: a count and, per row in
record-id order, the id, its row path and its key-binding path. A directory
witness holds at most `4 · len` items (a directory of `c ≤ len` chunks has at
most `c` buckets, `c − 1` branches, as many extensions and `c` value objects),
each at most `max(max_node_len(8), 2,051)` = 8,280 bytes; the verifier
reserves its work and allocation before walking it.

The query digest binds namespace, attribute, typed bounds, inclusivity, ordering
and projection. The response also binds the caller-selected genesis, height,
block hash and state root. The signed light client anchors this state root in an
accepted producer certificate and applies existing Arkiv row/lifetime checks.
As with equality proofs, completeness relies on the authenticated execution
invariant that indexes describe live rows; this is not a consensus or execution
proof. Ranges use the dedicated API; the text-query grammar keeps the
reference Arkiv rules. The separate light-node frontend now
exposes runnable numeric-range examples at `/queries` and a walkthrough at
`/range-explained`.

## Signed HTTP API

Send this request to `POST /signed/v1/query/range/verified` on a light node:

```json
{
  "height": "42",
  "namespace": "1",
  "attribute": "score",
  "valueType": "u64",
  "lower": {"value": "10", "inclusive": true},
  "upper": {"value": "20", "inclusive": false}
}
```

Omit `lower` or `upper` for a one-sided range. Numeric values and height/namespace
use the same strict string encodings as equality requests. Unknown fields,
including `limit` and `cursor`, are rejected. A successful response includes
`rows`, `termCount`, `postingCount`, `complete: true`,
`proofProfile: "range-complete-v1"`, the snapshot and certificate. Namespace
absence is `NamespaceNotFound`, while an existing namespace with no matches
returns an empty `rows` array.

For independent verification, send the same JSON to
`POST /signed/v1/query/range/resolve` on a full or light node to obtain
`{"request":"0x…"}`. Send that canonical request to
`POST /signed/v1/query/range` on a full node to receive `{"proof":"0x…"}`.
Decode the canonical request as `arkiv_db::proof::RangeRequest` and call
`arkiv_db::proof::verify_range(&request, &proof_bytes, caps, limits)`, after
independently accepting its snapshot identity and state root. The engine's
producer entrypoint is `Snapshot::prove_range`.

Validation covers a separate sorted-map trie oracle (including inline nodes,
long prefixes and empty gaps), independent row-model numeric boundary/extrema
checks, byte-identical proofs from reopened snapshots, unavailable unrelated
term/row nodes, malicious omissions/substitutions/truncations, and every resource
cap. `scripts/range-proof-smoke.py` starts isolated producer/full/light processes
to exercise the real HTTP flow and restart persistence.

## Inspect the exact branching witness

`POST /signed/v1/query/range/inspect` on a light node accepts the same selection
as `/query/range/verified`. After the signed header, lifetime, completeness, row
and key checks pass, it adds `canonicalRequest`, `canonicalProof`, and
`inspection`. Normal range proofs and their canonical bytes are unchanged.

The inspection preserves the equality inspector's `stateComposition` and
`pointPaths` formats for the catalog, rows and key bindings. `interval.nodes`
contains the actual depth-first terms-trie traversal. Each node identifies its
parent trace index and branch slot, exact RLP, hash, compressed path and prefix.
`proofIndex` identifies a supplied witness entry; an inline node shares the
index of the supplied ancestor containing its bytes. Child references distinguish
`open`, `outside`, and authenticated `empty` decisions. An outside hash reveals a
commitment and key prefix, not its descendant values. A visited leaf can be
outside the final bounds: for example, the exclusive boundary 20 may need to be
opened for `10 <= price < 20`, but is not included in the result.

`postingSets` links each included term node to its entire record-ID list and
how it was proven: `form` is `direct` (method `term-entry`: the ids are in the
term entry) or `chunked` (method `complete-directory-interval`); a chunked
posting's `directory` gives its root, the witness items supplied and the walk's
nodes in the same form as `interval.nodes`, each bucket entry decoded as its
chunk and container, and `containers` lists every chunk with its form (`list`
or `bitmap`) and id count. Each `interval.nodes` entry decodes its term
entries with their `postingCount`, `postingForm`, the direct `postingIds` and a
chunked posting's `directoryRoot`. Empty gaps use parent-authenticated empty
slots, divergent paths and excluded boundary entries.
Missing intersecting hash children always fail verification.

Inspection admits at most 1 MiB of binary proof and 16,384 visited interval nodes
including inline children, with the usual 8 MiB final JSON response limit.
Trace copies and decoding consume the engine's existing allocation/work budgets.
Exceeding any limit rejects the whole request; a successful trace is never
truncated. This display data does not add a browser verifier or change the trust
model: the hosted light node verifies against its authenticated proposer header.

The light-panel `/proof-inspector` defaults to this range trace and reuses the
existing Patricia inspector for catalog, row and key paths. Its supplied-node
list selects actual interval nodes; the initial tree focuses on the first
multi-child fork while earlier shared-prefix nodes remain reachable. The page
shows excluded boundary leaves separately from matching results and preserves
an explicit equality mode. Live read-only desktop/mobile checks passed on chain
9009 after upgrading only the light process and its panel, with chain identity
and retained headers preserved.
