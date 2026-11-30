# State tree exploration API

## Interactive API reference

Open `/docs` on the signed node public HTTP origin for the Scalar browser, or
download `/openapi.json` for use in another OpenAPI client. No separate DNS entry
or authentication is required. The browser sends requests directly to that same
origin; no third-party request proxy is used. The reference covers all signed-node
APIs, including this tree API. See
[node API reference](node-api-reference.md) for role and listener selection.

Select a request example, replace the illustrative height and namespace with
values from your node, and use **Test Request** to execute it. The catalog example
at height `0` is a useful first request (normally an empty tree). To navigate
populated trees, keep height fixed and copy nonempty `children[].path` values
(and, inside a bucket, `entries[].path` to select one entry); for a chunked
posting, copy its term entry's `decoded.termPath` to `termPath`.

Scalar JavaScript is loaded from jsDelivr at pinned version `1.72.2`; the
interactive UI requires access to that CDN. The specification and API stay on
the node. The HTML contains a direct specification link if the script cannot
load. No Rust dependency or frontend build step is needed. The embedded OpenAPI
schemas and examples live beside the handler in
`crates/arkiv-node/src/signed/state-openapi.json`; update them when the wire format
changes. The signed API uses the Arkiv entity profile and state layout 3 (at most 1,096 path steps).

## Endpoint

`POST /signed/v1/state/explore` is an additive, read-only diagnostic API on a
signed full node. It opens one actual node in a retained snapshot. It does not
scan or materialize a whole tree, accept arbitrary object IDs, expose host-map
contents, mutate state, or claim that a light node has verified the response.

```json
{"height":"2","map":"terms","namespace":"1","path":[]}
```

`height` is required and pins every request. The default map is `catalog`.
Namespace maps `records`, `keys`, `rows`, `terms`, and `postings` require a decimal
namespace ordinal. `path` defaults to `[]` (root). Each subsequent integer
selects branch slot 0–15 or extension child 16; at a bucket, the nibbles of
one entry's key below the bucket select that entry (a bucket of one entry
selects it). Returned child and entry paths can be submitted directly.
Catalog entries discover namespace IDs and the four namespace map roots. A
term entry exposes its posting: a posting of at most seven ids lists them
(`postingForm:"direct"`, `postingIds`); a larger one is chunked and exposes
its directory root (`postingForm:"chunked"`, `directoryRoot`). Open a chunked
posting's directory with `map:"postings"`, `termPath` equal to the term
entry's path, and `path:[]`; a direct posting has no directory and is not
found. The directory root is derived from that reachable term; callers cannot
supply it. The directory's `map.count` is the posting's id count (the term
entry records ids, not chunks).

Responses contain chain `identity`, the pinned `snapshot`, `certificateBytes`,
`verification:{status:"exploratory",source:"full-node"}`, `stateComposition`,
selected `map`, and `node`. Composition includes the canonical encoded state
header, domain, state root, catalog root/count, and host root/count. The engine
recomputes the state root and checks it against the retained signed certificate.
Storage loads verify content hashes. These checks protect server-side integrity;
they are **not independent verification in the browser**. For that, use the
existing light-node `/signed/v1/query/range/inspect` proof-verification route.

A node contains actual `rlp`, `hash`, `kind` (`branch`, `extension` or
`bucket`), `prefix`, `compressedPath` (an extension's path, a bucket's shared
path), a branch's `weight`, a bucket's `entries`, and child references; with an
entry selected, its complete `key` and its value (read from its value object
when the bucket holds it by hash). Prefix/path strings are hexadecimal nibbles
without `0x`; byte strings have `0x`. Children distinguish `empty`, `hash`, and
`inline`; inline RLP is taken from the embedded reference. No unloaded values
are invented. Empty maps return `node:null`; invalid routes fail, including
walking past a bucket. All integers potentially exceeding JS precision are decimal
strings. Node paths and slots are small JSON integers.

Decoded catalog entries expose namespace name/owner and map roots/counts. Term
entries expose attribute/type/value, existence-term flag, posting count, form,
direct ids or directory root. Key bindings expose record IDs. A directory
entry is a container: its chunk number, form (`list` below 1,024 ids, else a
2,048-byte `bitmap`), id count and its first 256 record IDs
(`idsTruncated` when it holds more). Rows expose record ID/key and cells with name,
attribute/field kind, type and readable value. Strings show at most 256 characters;
bytes show at most 32 bytes, with `valueTruncated` and original `byteLength`.
Complete bytes remain available in the raw node. Raw record values stay opaque.

Bounds are structural: maximum path steps are twice the longest term key
(1,096 for the 548-byte `TermKey::MAX_LEN` at the 512-byte indexed-string
ceiling; real paths are far shorter, since a branch exists only where the
entries below weigh more than 4,096 bytes),
with each selected map enforcing its smaller key bound.
A request traverses at most that root-relative path, the bounded catalog lookup,
and, for postings, one bounded term lookup. Empty/invalid paths never trigger a
scan. Node RLP plus the selected value are limited to 384 KiB before hex amplification;
serialized response is capped at 1 MiB. Existing request-size limits, four job
slots, and full-node storage locking apply. Oversized nodes fail explicitly.
Full state exploration may contend with other requests; it is a helper API,
not a bulk export or proof replacement.

Tests walk durable trees and validate every expanded hash/edge, inline children,
full entry keys, catalog-to-map roots, a chunked term's directory and its
container (form, count and ids), snapshot/state-header consistency, historic
empty roots, unknown height/namespace, bad routes, path bounds, and rejection
on light nodes.
