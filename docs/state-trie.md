# State trie: the persistent Merkle Patricia map

## Status and scope

The standalone crate `crates/arkiv-db-trie` is a persistent Merkle
Patricia map (`MerkleMap`) in state layout 3: the bottom of every map is a
**bucket**, one node holding every entry of a subtree whose entries weigh at
most 4,096 bytes, and values of more than 64 bytes are objects of their own
that a bucket references by hash. It has in-memory and stored nodes, lazy
fallible loading, a staging walk for atomic commits, a streaming builder
from sorted input, point- and interval-proof generation with strict
verifiers (`walk`, `walk_interval`), plus the order-preserving key encoders
the engine's maps use. It depends only on the vendored `alloy-trie` (for
`RlpNode` and the empty root), `alloy-primitives` and `alloy-rlp`; it has no
dependency on `arkiv-db` or on the storage contract, and it defines its own
loader and error types for the engine to map onto its own.

The engine is built on it: every engine map is a `MerkleMap`
with the key encodings below, and every engine state has a state root (see
[Engine integration](#engine-integration)). `DurableEngine` persists
the engine with bounded preflight/staging and stored-root publication; the
proof module composes the point proofs needed for complete Eq pages and
ranges. General point-read APIs are not implemented (see
[remaining work](#durable-integration-and-remaining-work)). Every statement about the crate is
backed by the tests listed in [Evidence](#evidence); the engine integration
section cites its own tests.

The design is `docs/proposals/2026-11-29-state-layout-3.md` ("Leaf
buckets" and "Chunked postings"). The two parameters of the trie layout are
the constants `BUCKET_WEIGHT` (`W` = 4,096) and `INLINE_VALUE_MAX` (`V` =
64) in `node.rs`. Postings (the record ids of a term) are the engine's:
they are direct ids or a directory of containers, an ordinary map of the
crate (see [Postings](#postings)).

## Node encoding

Nodes are RLP. `hp(path, f)` is the hex-prefix path encoding of the yellow
paper (appendix C): the first nibble is the flag `f`, plus one when the path
has an odd number of nibbles, which then carries the path's first nibble in
the low half of that byte; an even path leaves the low half zero. Flags 0
and 2 are the only ones used.

| Node | Encoding |
| --- | --- |
| Bucket | `[hp(shared, 2), [hp(rest_1, f_1), v_1, …, hp(rest_n, f_n), v_n]]` |
| Extension | `[hp(path, 0), child reference]` |
| Branch | 16 child references (`0x80` for an empty slot), then the weight of the subtree as an RLP integer (big-endian, no leading zero byte) |

- **Buckets.** Entries are in ascending key order. `shared` is the longest
  common prefix of the keys below the bucket's position (for a bucket of
  one entry, its whole remaining key, so that entry's `rest` is empty);
  `rest_i` is what remains of key `i`. A value whose encoding has at most
  64 bytes is `v_i` itself, an RLP string, under `f_i = 2` ("inline"). A
  longer value is a **value object** of its own and `v_i` is the RLP string
  of its 32-byte keccak256 under `f_i = 0` ("by hash"). A bucket of one
  entry plays the part of an Ethereum leaf.
- **Value objects** are the value's encoding as an RLP string (`b8 41 ‖ 65
  bytes`, …), and their id is keccak256 of those bytes. Nodes are RLP lists,
  so the first byte of an object tells a node (`c0`–`ff`) from a value
  object (`80`–`bf`).
- **Branches** carry the weight of every entry below them in the 17th item,
  which is always more than `W`.
- A **child reference** is the child's own encoding when that is shorter
  than 32 bytes (an *inline* child) and `0xa0 ‖ keccak256(encoding)`
  otherwise. A node's object id is `keccak256(encoding)`, the same 32 bytes
  its parent embeds. The store does not key objects by it (see
  [stored form](#stored-form)); every load checks the bytes against it.

Examples (`tests/it/map.rs`, `src/node/tests.rs`): the map `{ab cd: 01}` is
the bucket `c7 83 20abcd c2 20 01`; `{12: 05, 13: 06}` is `c6 31 c4 32 05 33
06` (shared nibble 1, rests 2 and 3); `{12: 07×65}` is `e6 82 2012 e2 00 a0
‖ keccak256(b8 41 ‖ 07×65)`; a branch over two hashed children with weight
5,000 ends in `82 13 88`.

The crate uses its own node types and decoder: paths are unpacked nibbles of
any length (engine keys reach 548 bytes, beyond `alloy_trie`'s 32-byte
`Nibbles`), and `alloy_trie::nodes::TrieNode::decode` panics on paths of
more than 32 bytes (`alloy_node_decoder_panics_on_paths_beyond_32_bytes`).
Extensions encode exactly as alloy's `ExtensionNode` does.

### Weight and the shape rule

The weight of an entry is its whole key's length in bytes, plus its stored
value length, plus two; the stored value length is the value's length when
it is at most 64 bytes and 32 otherwise. The weight of a set of entries is
the sum, so it depends on the entries alone, never on where they sit. The
node at a position (a nibble path) holds the entries whose keys start with
it:

1. no entries: an empty slot;
2. one entry, or entries whose weight is at most `W`: a bucket;
3. otherwise a branch at the first nibble where the keys differ, below an
   extension over the nibbles they share beyond the position.

The root is the node at the empty position: a map whose entries weigh at
most `W` (or that has one entry) is one bucket. The root is always
referenced by hash, whatever its size; the root hash is
`keccak256(root encoding)`, and `EMPTY_ROOT_HASH` for the empty map. The
root therefore depends only on the key/value set.

### Strict decoding

Decoding is strict and total: it never panics, accepts only the encoding
the encoder produces for some node (`encode(decode(bytes)) == bytes`,
checked on 20,000 mutated inputs), and refuses, from the bytes alone:

- a bucket without entries, an entry without a value, entries that are not
  an RLP list;
- entries out of order, an entry repeated, a key that is a prefix of
  another;
- a shared path that is not the longest: for several entries, rests whose
  first nibbles agree (sorted and prefix-free, the first and the last
  rest's first nibble decide); for one entry, a nonempty rest;
- an empty value, an inline value of more than 64 bytes, a value reference
  that is not 32 bytes;
- a bucket of several entries whose weight is over `W` even if it sat at
  the root (each key at least as long as its nibbles below the position);
- a branch with fewer than two children, a branch weight at or under `W`,
  one that is not a canonical integer (empty, a leading zero, more than
  eight bytes);
- an empty extension path, an extension without a child, an inline child
  of 32 bytes or more, bytes after the node, any non-canonical RLP or
  hex-prefix.

A value object is refused unless it is a canonical RLP string of more than
64 bytes occupying the whole object; a value of 64 bytes or less held by
hash is therefore refused wherever its object is read (by `get`, the
iterator, the proof generators and both verifiers).

What a node's depth decides is checked wherever the depth is known (every
map operation, `walk`, `walk_interval`): every key of a bucket ends on a
byte boundary and within the key type's `MAX_LEN`; a bucket of several
entries weighs at most `W` at its depth; an extension's child is a branch.
The verifiers also refuse a node that weighs as much as or more than the
branch above it (a branch's weight is the sum of its children's, each at
least four). A branch's weight is checked against its children where all
of them are read: a merge refuses a branch whose children's weights do not
add up to it, a collapse one whose remaining child weighs otherwise. A
wrong weight that keeps a branch over `W` is not detectable from one path;
such a trie hashes to a root an honest map never has.

## Canonical shape and the root

Every update restores the shape rule, which [Weight and the shape
rule](#weight-and-the-shape-rule) states. An update walks down iteratively
to the bucket the key belongs to (or to where the key leaves the trie),
decides the node there, and rebuilds the path bottom-up:

- **At a bucket**, the key is inserted, replaced or removed among its
  entries, and the node for the new entries is built by the shape rule
  (`map::build`): a bucket over their longest common prefix, or, when they
  weigh more than `W` and are several, a **split**: a branch at the first
  differing nibble (below an extension over shared nibbles) whose children
  are decided the same way, recursively while a child still weighs more
  than `W`.
- **Leaving an extension** inside its path (an insert), the key gets a new
  branch there holding the rest of the extension (over the old branch,
  whose stored link is kept) and a bucket of the new entry. The new
  branch's weight is the old branch's plus the entry's, so the old branch
  is examined (loaded if stored).
- **On the way up**, each branch's weight changes by what the subtree below
  it changed (`after = weight − child before + child after`; a branch whose
  weight is not above its child's is `Inconsistent`). A branch left with
  one child **collapses** into it (the slot's nibble goes in front: a bucket
  or an extension absorbs it, a branch gets an extension over it); a branch
  left with several children whose weight is at or under `W` **merges**:
  every child is loaded (they are all buckets, else `Inconsistent`) and
  their entries become one bucket. A merge can repeat higher up, since every
  ancestor's weight drops by the same amount. An extension puts its path in
  front of the node below it (so an extension over a merged bucket becomes
  one bucket).

There is no hysteresis: entries added and removed at the threshold split
and merge each time.

The update's stack is the path (a `Vec`), not the call stack. Hashing a
new tree (`NodeBox::reference`), staging, preflight, dropping a tree, and
the test oracle recurse once per node on a path; the crafted paths of
thousands of nodes in the tests run on threads with large stacks.

Root hashing never reads the store: a stored link's hash is its id, and only
nodes and value objects built in memory are encoded and hashed (once; the
reference or id is cached). `MerkleMap::root_hash` is therefore infallible.

Evidence: after random insert/replace/remove histories (key lengths 1, 2,
8, 21, 32, 33, 88 and 600 bytes, dense and sparse key alphabets, values of
1 to 100 bytes, so both kinds of value and every split and merge) the root
equals the independent reference construction in `tests/support`, which is
itself checked against encodings derived by hand; permuted insertion orders
with decoys, removed again, and stale values of the other kind replaced
give one root; retained versions are unchanged; the threshold is exact (a
set of weight `W` is a bucket, `W + 1` splits, back to `W` by a replacement,
a removal or a value crossing 64 bytes merges); recursive splits through a
long shared prefix and their merges match the reference
(`tests/it/map.rs`).

## Keys and their encodings

`TrieKey` bounds a key type's encoded length by `MAX_LEN` (at least one
byte, checked at compile time) and fixes its encoding; the map orders entries
by the unsigned bytewise lexicographic order of the encodings (a proper
prefix first), so iteration is in encoded order. Keys may have any length up
to `MAX_LEN`. The contract (see `codec.rs`): encodings are injective and
canonical (`decode` rejects every byte string `encode` does not produce),
order-preserving and **prefix-free**: no encoding is a strict prefix of
another. Branches carry no value, so a key that is a strict prefix of a
stored key cannot be represented once the subtree holding both is a branch;
buckets refuse such pairs as well, so that the shape stays a function of
the entries. `insert` rejects one with the caller error
`TrieError::KeyNotPrefixFree` before changing anything, while `get`,
`remove` and proofs simply answer absence for it. `MAX_LEN` is a
safety bound, used to reject stored buckets holding a key that exceeds it
or ends inside a byte (`TrieError::Inconsistent`), never to preallocate. Fixed-width
keys (`u64` big-endian, `[u8; N]`, the engine's ids) are trivially
prefix-free and keep their exact widths in their own decoders;
`order::ByteKey<MAX>` is a bounded variable-length byte-string key (the
empty string included). `is_prefix_free` checks a key set in tests.

`arkiv_db_trie::order` provides the order-preserving building blocks for
composite keys:

- `encode_bytes(bytes)` writes a self-delimiting string: `00 → 01 01`,
  `01 → 01 02`, every other byte as is, then a `00` terminator. The
  terminator occurs nowhere else, so the encoding is prefix-free; the
  escapes keep the order of `00 < 01 < 02…` and the terminator is the
  smallest byte, so encodings order exactly as the strings (`"" < "a" <
  "a\0" < "aa"`). `escape_bytes` is the same without the terminator; it is a
  prefix of the encoding of exactly the strings that start with its input,
  so the run of those strings is `[escape(p), prefix_successor(escape(p)))`.
  `decode_bytes` rejects a missing terminator, a bad escape and an
  over-long value. (FoundationDB's tuple form, `00 → 00 ff` with a `00`
  terminator, is self-delimiting only with one byte of lookahead: `61 00`
  (`"a"`) is a strict prefix of `61 00 ff 00` (`"a\0"`), so it is not
  prefix-free as a whole key and is not used.)
- `prefix_successor(p)` increments the last byte of `p` below `ff` and drops
  the rest (none for an empty or all-`ff` prefix: unbounded). It is the
  exclusive end of a prefix run, not the successor of one key.
- `encode_shifted(bytes)` (for strings without `ff`, such as UTF-8) writes
  every byte plus one and a `00` terminator: exactly `len + 1` bytes,
  prefix-free and order-preserving for the same reasons, without the
  worst-case doubling of escapes. `shift_bytes` is its unterminated prefix
  form. (The padded fixed-width encoder of state layout 1 was removed.)
- Fixed-width fields (bytes, big-endian integers) compare as their values,
  and concatenated fixed-width fields compare as tuples, because each field
  starts at the same offset in every key.

Evidence (`tests/encoding.rs`): random strings biased toward empty strings,
trailing zeros, `00`/`01`/`ff`-heavy strings, prefixes of other strings and
maximum lengths (for maximum lengths 0, 1, 2, 3, 20 and 64) order exactly as
Rust's slice ordering under both encodings, the encoded sets are
prefix-free, unterminated forms select exactly the extensions, and the
composite `(name ≤ 20, tag, presence, value ≤ 64)` orders exactly as the
Rust tuple ordering, is prefix-free, puts existence (`presence = 0`) before
an empty value, and a map keyed by it iterates in tuple order.

The engine key encodings (implemented in
`crates/arkiv-db/src/layout.rs`) and the resulting bounds (see
[Depth bound](#depth-bound) and
[Nodes an update creates](#nodes-an-update-creates)). `L` is the longest
key and `ℓ` the largest entry weight less one, divided by the smallest
(0 when every entry of the map weighs the same):

| Map | Key encoding | Bytes (L) | Entry weights | ℓ | Nodes on a path (≤ 2·L + 1) | New nodes per update (≤ 2·L + 16 + ℓ) |
| --- | --- | --- | --- | --- | --- | --- |
| catalog | `NamespaceId` big-endian | 8 | 42 (values by hash) | 0 | 17 | 32 |
| host | raw `[u8; 32]` | 32 | 38–98 | 2 | 65 | 82 |
| records (raw) | `bytes⁰(key)` (escaped, `00`-terminated) | 1–41 | 7–107 | 15 | 83 | 113 |
| keys | RecordKey `len ‖ bytes` | 2–33 | 12–43 | 3 | 67 | 85 |
| rows | `RecordId` big-endian | 8 | 16–74 | 4 | 17 | 36 |
| posting directories | chunk number (`RecordId >> 14`) big-endian | 8 | 12–74 | 6 | 17 | 38 |
| terms | `bytes⁰(name) ‖ tag ‖ presence ‖ value` (`text⁺` for `Str`, fixed-width term bytes otherwise) | 4–164 under the default limits (548 at the ceiling) | 22–230 (614) | 10 (27) | 329 (1,097) | 354 (1,139) |

Every update also creates the value object of its value when that is held
by hash. These are bounds from the shape rule; for the engine's key sets
the paths are far shorter, since a branch exists only where the entries
below weigh more than 4,096 bytes.

## Depth bound

A key of `L` bytes has `2L` nibbles. Every branch on its path consumes one
nibble, every extension at least one and is followed by a branch, and the
path ends at one bucket, so a path has at most `2L + 1` nodes. A lookup
visits at most `2L + 2` (the path, and the value object of a value held by
hash). A branch exists only where the entries below weigh more than `W`, so
the bound is reached only by keys longer than about `W / 2`: with keys of
2,048 bytes, two entries weigh more than `W`, the key set parting from the
zero key at every nibble (`deep_keys`) has a branch at every nibble of the
zero key, and its lookup visits exactly `2L + 1 = 4,097` nodes
(`the_path_bound_is_reached_by_keys_longer_than_half_the_weight`). For
shorter keys every lookup visits exactly the reference's path
(`lookups_visit_exactly_the_reference_path`, key lengths 1 to 300).

### Nodes an update creates

The nodes an update creates are the ones the next root computation
encodes (and, at 32 bytes or more, hashes) and the next staging walk may
emit, so they, not the visits, bound the rehashing work of one entry
write. Let `ℓ` be the largest entry weight less one, divided by the
smallest (`ℓ = 0` when every entry weighs the same):

- **An insert** rebuilds the nodes above its bucket (at most as many as
  nibbles above it) and replaces the bucket by a bucket or by the subtree a
  split makes. In that subtree at most one child of a branch weighs more
  than `W` (the bucket weighed at most `W`, so two would need the new entry
  in both), so its branches form a chain; every branch of the chain but
  the last has a light bucket beside the heavy child, and those light
  buckets weigh less than the new entry in all, so there are at most `ℓ` of
  them; the last branch has at most sixteen buckets. Nibbles bound the
  ancestors, branches and extensions together by `2L`: **at most
  `2L + 16 + ℓ` nodes**, and the new value's object when it is held by
  hash. A replacement that makes its entry heavier is bound the same way.
- **A removal** (or a replacement that makes its entry lighter) rebuilds
  the nodes above the point where the shape ends: a bucket, a collapse or a
  merge replaces nodes rather than adding to them. **At most `2L` nodes.**

Visits: a lookup and an insert of a new key visit at most `2L + 2`; a
removal or a replacement visits its path (`2L + 1`), the removed or
replaced value when held by hash (1), the siblings of the first merging
branch (15), or of a collapse (1), and the siblings of the branches a merge
repeats in, which weigh less than the removed entry in all (`ℓ`): **at most
`2L + 17 + ℓ`**.

The uniform-weight bounds are reached exactly
(`update_creation_bounds_are_reached` in `tests/it/store.rs`, keys of 200
bytes with 62-byte values and of 230 bytes with 65-byte values, so that
every entry weighs 264: fifteen are one bucket, sixteen a branch): with
side keys parting from the zero key at each of its first `2L − 1` nibbles
and fifteen keys differing only in the last nibble committed, inserting the
sixteenth stages exactly `2L + 16` nodes (and its value object), which are
exactly the objects of the new trie that the old one lacks according to
the reference construction; removing it again visits exactly `2L + 16`
nodes (`2L + 17` with the value by hash) and stages exactly `2L`, all
already stored. With unequal weights
(`the_insert_bound_with_unequal_weights_is_reached`: 200-byte keys, values
of 30 to 64 bytes, so `ℓ = 1`) a bucket of fifteen spine keys and one light
key under a branch at each of the first `2L − 2` nibbles splits, when the
heaviest key joins it, into a branch whose spine child is a branch over
sixteen buckets, beside the light key's bucket: exactly `2L + 16 + ℓ` new
objects, those the reference's new trie has and its old one lacks. Random
histories on reopened maps stage no more than
`2L + 17 + ℓ` objects per update. Values of the engine maps are in the table
above. A per-entry-write bound for the engine's metering (`RootUpdate`)
uses these, not the path bound, when it counts rehashed nodes.

## Stored form

A committed object is stored under a **locator** (`u64`, zero meaning
none): a number the store hands out once, from one counter, in the order a
commit writes its objects. Its **stored form** is its canonical encoding
(the bytes above, which the state root and the proofs are made of)
followed by the locators of everything it references by hash, 8 bytes
big-endian each, in the order the canonical encoding names them:

- a branch: its hashed children, in slot order;
- an extension: its child, when hashed;
- a bucket: its values held by hash, in entry order, then the nested map
  roots named by its inline values, in entry order (a chunked posting's
  directory root, which is a 40-byte value and so always inline);
- a value object: the nested map roots its value names (a catalog value:
  one per non-empty namespace map); other value objects have none.

The canonical part is one RLP item and gives its own length, so the
locators are the rest (`split_stored`). How many a value names is decided
by the map's value type (`TrieValue::nested_count`, answered from the
value's canonical bytes), never guessed from bytes; the decoder hands them
to the value (`TrieValue::locate`) and refuses a stored form with too few,
too many or trailing bytes. Inline nodes carry no locators (they cannot
reference a nested map's root: such a bucket is at least 40 bytes).

Nothing is shared: every reference in a state has its own stored copy,
written when the node is staged, so two equal nodes in two places are two
objects under two locators, and every stored object has exactly one parent
in a state. Engine collection relies on that
([pruning design](pruning-design.md#physical-deletion-phase-2-dead-lists)).

## Links, handles, loading and errors

```text
Link<V>    = Empty | Mem(Arc<NodeBox<V>>) | Stored(StoredRef)
StoredRef  = { id: ObjectId, locator: Locator }     // locator 0: known by hash only
NodeBox<V> = { node, rlp: OnceLock<RlpNode>, from_store: bool, locator }
Node<V>    = Bucket { shared, entries: [Entry { rest, value: Held<V> }] }
           | Extension { path, child: Link<V> } | Branch { children: [Link<V>; 16], weight }
Held<V>    = Inline { value, len } | Object(Arc<{ value, id: OnceLock }>) | Stored(StoredRef)
MerkleMap<K, V> = { root: Link<V>, len: u64 }         // O(1) clone
```

A handle is a root link plus the entry count; the count is kept in the
handle and must be committed by whoever stores the root
(`MerkleMap::from_stored(root, len)` accepts the empty root only with a
zero length and rejects every other pairing of the empty root or a zero
length). Updates copy one key path (and the buckets a split or a merge
rebuilds) and share everything else in memory, so older handles stay
valid. A bucket decoded from the store holds its values by hash as
`Held::Stored` references; an update that rebuilds the bucket keeps them
without reading them. The object space is not part of the handle: the host
chooses the loader (and so the space) for each operation. A reference
decoded from canonical bytes alone (a proof's) has no locator and is never
read: the map reports `TrieError::Unlocated`.

Handles and nodes hold no store, loader, context or cache reference. Every
operation that can reach a stored link or value object takes a loader by
reference:

```rust
pub trait NodeLoader<V: TrieValue> {
    type Error: From<TrieError>;
    fn read(&self, at: &StoredRef) -> Result<Option<Vec<u8>>, Self::Error>;
    fn load(&self, at: &StoredRef) -> Result<Arc<NodeBox<V>>, Self::Error>; // default: read + decode_stored
    fn load_value(&self, at: &StoredRef) -> Result<V, Self::Error>;       // default: read + decode_stored_value
}
```

`NodeBox::decode_stored(at, bytes)` splits the stored form, checks
`keccak256(canonical part) == at.id`, decodes strictly, gives every
reference by hash its locator from the table (and every nested root of an
inline value its own), turns inline children into `Mem` nodes and marks
every node it produces `from_store`, the root with `at.locator`.
`decode_stored_value` checks the hash, the value object's form, the
value's codec and its locator count. Shapes that hash
correctly but are not canonical are errors, not answers: inside one object
they are `TrieError::Malformed`; across objects or at a depth (a stored
non-root node shorter than 32 bytes, an extension whose stored child is not
a branch, a bucket key ending inside a byte or beyond the key type's
`MAX_LEN`, a bucket of several entries over `W` at its depth, branch
weights that disagree with their children) they are
`TrieError::Inconsistent`. The bound comes from the key type, never from a
requested key, so an unrelated bucket is not judged by a query's length.
A host with its own storage error type implements `read` with that type and
gets it back unchanged from every operation (trie failures arrive through
`From<TrieError>`: `Missing` maps to "object missing", `EmptyValue` to a
caller error, everything else to "corrupt"). A host with a bounded
decoded-node cache keyed by (space, map kind, locator, object id)
overrides `load`; decoded nodes own nothing that points back at the cache,
so the cache never creates reference cycles and can be dropped at any time.
The map kind belongs in the key because the decoded node type depends on
the value type, and the id because a locator a crash handed out again
names another object. Such a host may also override `load_value` to retain
decoded values, calling `decode_stored_value` on a miss; the engine's
cache does, under the same keys (a node and a value object never share a
locator).

Reading a missing, corrupt or unreadable object (node or value object) is
an error from `get`, `insert`, `remove`, iteration (the error is yielded,
then the iterator ends) and proof generation; it is never reported as an
absent key. `insert` and `remove` return the value they replaced or
removed, so they read it when it is held by hash.

### Visit counting

Every operation reports a `Probe { nodes, loads }`. `nodes` follows the
trie visit semantics of the engine's `PhysicalTrace`: every node an
operation examines counts once, whether it was in memory, served by a cache
or loaded, inline children included, and so does every value held by hash
the operation reads (from a value object or from memory alike). A lookup
counts the key's path and its value when held by hash; an insert the path,
the branch below an extension the key leaves, and a replaced value held by
hash (`put` does not read it); a removal the path, the removed value held
by hash (`delete` does not read it), and the siblings a collapse or a merge
examines; an iterator its seek path, every node it
steps into and every value held by hash it yields. Nodes an update creates
are not visits. `loads` counts stored links and value objects followed
through the loader and is physical instrumentation. Evidence: a map
reopened from the store reports the same `nodes` as the in-memory original
for each of 300 lookups per key length and for a full iteration, while
`loads` differ, and a caching loader leaves both unchanged on a warm read
while making no store read.

## Values and nested maps

`TrieValue` values encode canonically and never to the empty string, and
report their encoded length: `TrieValue::encoded_len` (by default the
length of `encode`) is what `MerkleMap::insert` asks, before it visits or
reads anything, to reject an empty value with `TrieError::EmptyValue`, to
place the value inside the bucket (at most 64 bytes) or as a value object,
and for the entry's weight. A type that knows its length without encoding
overrides it, which keeps inserting a value that holds nested maps from
hashing them. The crate's own `Vec<u8>` value can be empty, so this is a
caller error, not a panic; the map panics if an encoding it hashes is empty
or disagrees with `encoded_len`, which only an inconsistent implementation
can cause. A value object's id is computed when the bucket holding it is
first encoded, not at insert. A value may hold nested maps (a chunked
posting's directory in a term entry): it encodes the nested root, which is
the hashing hook, and implements `stage_nested` to stage the nested map's
new nodes, which is the staging hook.

`MerkleMap::put` and `MerkleMap::delete` are `insert` and `remove` that do
not read the value they replace or remove: they report only whether the key
was present, and so skip the visit of a replaced value held by hash. The
engine uses them wherever it discards the old value (the catalog entry of a
written namespace, raw puts and deletes, row patches and deletes, term
entries and directory containers).

## Staging and commits

`MerkleMap::stage(sink)` walks from the root in post-order and emits, for
every node built in memory that must be an object (the root, whatever its
size, and every other node of 32 bytes or more) and for every value
object built in memory, its id and stored form; the sink answers with the
object's locator (`ObjectSink::record`), so a parent is encoded after its
children with their locators. Inline nodes are never emitted (they are
part of their parent's bytes). The walk stops at stored links and at
`from_store` nodes and reports each such reference a new object or root
makes to the sink (`ObjectSink::keep`): the committed objects the new
state keeps. Its invariant: a `from_store` node's bytes are committed in
the map's space under its own locator, or inside an ancestor's object, and
updates never place a loaded node into a new version except as the
unchanged inline child of a rebuilt node or through its original stored
link; a loaded node placed unchanged in memory (as a root, or as the child
of a new node) keeps its locator and is not written again. For each value
of a new bucket (inline or in a new value object) the walk calls
`TrieValue::stage_nested` (same space), which stages the nested map and
names its root's locator; `stage_with` hands the values to a closure
instead, for nested maps in another space (the catalog's namespace maps).
The host gives each space its own sink. Staging hashes whatever is not
hashed yet and reads nothing.

Nothing is deduplicated: a node held in two places of the new state is
emitted twice and gets two locators, and the walk visits every new node
reachable from the root and every value of a new bucket. Its work is the
number of new objects reachable from the root, which the updates since the
last commit created, plus the entries of the new buckets. A stored object
kept twice (one stored link in two positions) would break collection's
one-parent rule; the engine's sink refuses it.

`preflight_with` checks the size bound of every new node and new value
object (canonical part plus its locator table) against the object ceiling
before anything is encoded or hashed, and `try_stage_with` stops at the
first sink, budget or nested failure; new nodes and new value objects both
spend the `StageBudget`.

After the staged objects are committed, `to_stored(root locator)` gives a
handle whose root is a `Stored` link, so the in-memory nodes can be
dropped and later staging starts empty.

Evidence (`tests/it/store.rs`, `tests/it/bounded_stage.rs`, `src/map.rs`
and `src/node/tests.rs` unit tests): the staged objects of a map, resolved to canonical bytes,
equal the objects the reference construction derives (root, nodes of at
least 32 bytes and value objects), children before parents and once per
reference; stored forms round-trip and a stored form with a locator table
too short, too long or followed by trailing bytes is refused, as is a load
whose locator names another object (hash mismatch); after updates on a
map reopened from its root, the staged objects are new and every
committed object they reference is reported kept; a collapse over a stored
branch keeps its link (one object staged) and a merge loads its stored
siblings; a loaded node placed unchanged in memory keeps its locator and
is not staged; nested maps (a test value that holds a map handle, as a
term entry holds a chunked posting's directory) are staged through the
hook, equal nested maps once per reference, and through `stage_with`
into a second sink; everything reopens and reads lazily; the old root
stays readable.

## Building from sorted input

`SortedTrieBuilder` emits the same objects (stored forms, children
before parents, the sink handing out locators) as the persistent map from
strictly increasing, prefix-free encoded keys and nonempty encoded values,
with bounded memory. It emits a value object when its entry is pushed, and
a node once its shape is decided: when the entries below its position are
complete (the next key leaves the position), or, for a bucket below a
branch, once that branch is known to weigh more than `W` counting its open
part (then nothing can merge it again). Until then it holds the entries of
subtrees that may still become one bucket: at most `W` bytes of weight,
plus the last entry. Beyond them it keeps the previous key, a reusable
encoding buffer and the branches on the rightmost path (sixteen sealed
references or held subtrees each). A completed branch whose entries weigh
at most `W` becomes one bucket of its children's entries, positioned
wherever its parent puts it. Invalid input is rejected before the builder
or the sink changes; a sink failure poisons the builder.

Evidence (`tests/it/sorted.rs`, `src/sorted.rs` unit tests): for random
streams (keys up to 80 escaped bytes, values of 1 to 200 bytes, repeated
values), RLP boundary sizes, long shared prefixes around the threshold and
inline roots, branches and buckets, the builder's root and objects equal
both the persistent map's staging and the reference construction, byte for
byte, and the result reopens, iterates and proves; over 100,000 `u64` keys
the builder never holds more than `W` plus one entry of weight and retains
under 48 KiB.

## Proofs

A proof for key `k` in one map is the root node followed by every
hash-referenced node on `k`'s path, in path order, and, when `k` is present
with a value held by hash, its value object as the last item. Inline nodes
travel inside their parent. The path ends at the bucket `k` belongs to
(inclusion when one of its entries is `k`, absence when none is), at an
extension diverging from `k`, at a branch whose slot for `k` is empty, or
at a branch `k` ends at. The empty map's proof is empty.
`MerkleMap::proof` yields the items lazily, one per `next`, so a host can
charge each item before it is produced and stop without further work
(the engine's proof generators charge `ProofNode` and `ProofByte` per item;
see [proof charges](eq-proof-charges.md)).

### The strict verifier

`walk(root, key, nodes) -> Result<Option<Vec<u8>>, ProofError>` returns the
value the proof establishes; it never takes a claimed value. It enforces:

1. empty map ⇔ `root == EMPTY_ROOT_HASH` and no items (items with the empty
   root are rejected, although `keccak256(0x80)` is the empty root);
2. `keccak256(nodes[0]) == root`, whatever the node's length;
3. every later node is at least 32 bytes and hashes to the 33-byte reference
   the walk reached along the key's nibbles; inline children are decoded in
   place;
4. the terminal is a bucket (inclusion when an entry's key is the key,
   else absence), an extension diverging from the key (including a path the
   key ends inside), an empty branch slot, or a branch the key ends at
   (`KeyEndsAtBranch`) (absence); nothing may follow it (`TrailingNodes`),
   except, for an included value held by hash, exactly one value object
   that hashes to the bucket's reference and is an RLP string of more than
   64 bytes;
5. a hash reference reached with key nibbles left, or an included value
   held by hash, with no next item is `Incomplete`, never absence, and the
   bucket's hash of the value is never returned as the value;
6. every node decodes strictly ([Strict decoding](#strict-decoding)); an
   extension's child must be a branch; every key of the terminal bucket
   ends on a byte boundary, the bucket weighs at most `W` at its depth when
   it has several entries, and every node weighs less than the branch above
   it.

Missing, extra, duplicated, reordered and separately supplied inline items
therefore all fail. The walk is iterative, allocates in proportion to its
input and never panics. `inspect_path` runs the same walk and returns its
trace (`PathNode`: kind, source, depth, path, children, a branch's weight,
a bucket's entries).

Any byte string can be queried. Branches hold no values, so a key that is
prefix-related to a stored key (it ends inside a path or at a branch, or
extends a stored key) is proven absent, which is the truth; it can never be
proven included. A verifier composing proofs encodes the key itself, with
the map's `TrieKey`, before calling `walk`. Evidence:
`prefix_related_keys_are_proven_absent_never_included` in `tests/it/proofs.rs`
and `tests/it/variable_keys.rs`.

### Complete intervals

`MerkleMap::interval_proof(&KeyRange)` emits a complete witness for an
interval of raw encoded byte strings, each end `Included`, `Excluded` or
`Unbounded` (`KeyRange::prefix(p)` is `[p, prefix_successor(p))`): every
node that can hold a key of the interval, in depth-first key order, buckets
whole, each bucket followed by the value objects of its entries in the
interval whose values are held by hash, in key order (entries outside the
interval need none). `walk_interval(root, &range, nodes, IntervalLimits {
max_entries, max_key_len })` verifies it and returns every entry in the
interval. Both open exactly the children for which
`KeyRange::may_hold(prefix)` holds: a subtree whose keys all extend the
nibble path `prefix` is skipped only when `prefix` differs from the lower
endpoint at a nibble where it is smaller, or its smallest completion
(`prefix`, plus a zero nibble when it ends inside a byte) is above the upper
endpoint (or equal to an excluded one). An empty interval (`lower > upper`,
or equal endpoints with either excluded) has an empty witness. A missing
intersecting child or value object, an extra item, more than `max_entries`
entries, or a key/path beyond `max_key_len` fails the whole walk; a limit
never yields a truncated successful result. Every node is checked as `walk`
checks the nodes of a path. `inspect_interval` returns the trace: every
visited node, its child decisions and every entry of every visited bucket
(key, inline value or value read from its object, whether it is in the
interval); the trace's nodes and entries together are limited to
`MAX_INTERVAL_TRACE_NODES`.

### Why `alloy_trie::proof::verify_proof` is not the verifier

`alloy_trie`'s verifier walks Ethereum tries and reads no bucket, so it
cannot verify these proofs at all. Its rules are also lenient in ways this
crate's verifier must not be: it compares a caller-claimed value with what
it read, treats "the proof ended before the key's path did" as a value of
`None`, and accepts a node supplied after a leaf whose value is that node's
reference. The corresponding forgeries are cases `walk` rejects
(`tests/it/proofs.rs`): every truncation of an inclusion proof, including
the one that drops only the value object, is `Incomplete`; an item after
the terminal (a node whose reference is the stored value, or a value object
for an inline value) is `TrailingNodes`; another value object in place of
the right one is `HashMismatch`.

## Evidence

Run `cargo test -p arkiv-db-trie --offline` (all tests below also run in
`cargo test --workspace --offline`). The oracles are independent of the
crate: `BTreeMap` models, and the reference construction in
`tests/support/mod.rs`, written from the proposal's text with its own RLP,
hex-prefix, weight and shape code (it reads only `W` and `V` from the
crate) and checked against encodings derived by hand. Visit counts are
hand-derived literals from crafted key sets.

| File | Establishes |
| --- | --- |
| `src/node/tests.rs` (unit) | Bucket, branch and value-object encodings by hand; extensions equal alloy's; strict decoding round trips; one test case per refusal of the decoder and of value objects; hash check on load; `object_references` tells nodes from value objects; 20,000 mutated inputs never panic and only canonical bytes decode; alloy's decoder panics on a 35-byte path |
| `src/nibbles.rs`, `src/order.rs` (unit) | Hex-prefix vectors and rejections; escaped and shifted field vectors, `prefix_successor` |
| `src/reach.rs`, `src/sorted.rs`, `src/map.rs` (unit) | The reachability walk reports every node and value object once with its kind; references followed from the root reach exactly the staged objects; the sorted builder's memory stays bounded by `W`; staged handles release their dirty nodes |
| `tests/it/map.rs` | Random histories against `BTreeMap` and the reference for key lengths 1–600 with values held both ways; history independence; retained versions; split and merge exactly at the threshold; recursive splits; lookups visit exactly the reference's path; the path bound `2L + 1` reached with 2,048-byte keys; empty and one-bucket maps; handle validation; empty values rejected by `insert` before any visit or read |
| `tests/it/proofs.rs` | Proofs equal the reference for key lengths 1–88; `walk` gives the model's answer; truncations, trailing items and swapped value objects rejected; randomized mutations (bit flips, truncations, reordering, duplication, extra and inline nodes, wrong roots, other keys and versions) rejected or give the honest answer; forged buckets (entries reordered, repeated, removed or added, a wrong shared path, an inline value over 64 bytes, a short value object under a matching hash) rejected under the trusted root and, where non-canonical, under the forger's root, and in interval witnesses; self-consistent adversarial tries and garbage never panic; old proofs verify against old roots; lazy, counted generation; traces of inline and hashed nodes and every terminal; prefix-related keys proven absent, never included |
| `tests/it/variable_keys.rs` | Variable-length prefix-free `ByteKey`s (`00`/`01`/`ff`-heavy, the empty key, maximum length) against a byte-ordered `BTreeMap`: histories, lookups, typed and raw seeks, retained handles, roots and point proofs equal to the reference, complete interval proofs over random endpoints and prefix runs (omissions, extras, entry and key-length limits rejected), stored reopen/walk/prove; a non-prefix-free codec rejected by `insert` without change |
| `tests/it/store.rs` | Staging equals the reference's objects byte for byte; reopened maps read lazily with residency-independent visit counts; lazy updates load only touched paths; restaging is complete, minimal and bounded; the per-update bounds reached exactly, with uniform weights and with unequal ones (`2L + 16 + ℓ` for `ℓ = 1`: a split into a chain with a light bucket); `put` and `delete` make the maps `insert` and `remove` make without reading the replaced value; collapses and merges load stored siblings; walks reach exactly the objects of their version; missing and corrupt nodes and value objects and host loader errors surface as errors; caching loader; nested maps through the hook and `stage_with`, also when another value type staged a byte-identical bucket first; hash-valid non-canonical tries (shape, depth-dependent weight, forged branch weights) rejected by the map and by `walk`; node sizes within `max_node_len` |
| `tests/it/sorted.rs` | The streaming builder equals the persistent map and the reference, byte for byte; input errors change nothing; sink failures poison it |
| `tests/it/interval_*.rs`, `tests/it/adversarial_bounds.rs` | Intervals against a sorted model over single buckets and branches, with inline and hashed values; the reference's complete witness of every key equals the producer's; traces of open, outside and empty slots, inline nodes and their supplied ancestor, extension edges, buckets with excluded entries and value-object indexes; the trace limit; hand-built malformed witnesses; `may_hold` never prunes an intersecting prefix |
| `tests/it/bounded_stage.rs` | Preflight rejects oversized nodes and value objects and exhausted budgets before encoding; staging spends exactly the preflight's visits and stops at the first failure |
| `tests/it/encoding.rs` | Order preservation, prefix-freeness and uniqueness of the escaped, shifted and composite encodings |
| `tests/it/explore.rs` | The explorer reaches exactly the root-reachable nodes, selects every bucket entry by its route and reads values held by hash |

## Postings

A term entry's value is its **posting**, the ordered set of record ids
that hold the term (`crates/arkiv-db/src/posting.rs`). Its first eight
bytes are `len`, the number of ids (big-endian, never zero); the rest
follows from `len` alone:

| `len` | Value | Bytes |
| --- | --- | --- |
| 1 to 7 (`POSTING_DIRECT_MAX`) | `len ‖ id₁ ‖ … ‖ id_len`, each id eight bytes big-endian, strictly ascending (*direct*) | 16 to 64 |
| 8 or more | `len ‖ directory root` (*chunked*) | 40 |

Both forms are at most 64 bytes, so a term entry is always inside its
bucket. A record id is cut into a **chunk** number, `id >> 14`
(`POSTING_CHUNK_BITS`), and its low 14 bits. A chunked posting's
**directory** is an ordinary map of this crate from the chunk number (a
`u64` key, eight bytes big-endian) to a **container** of the low parts of
the posting's ids in that chunk; a chunk without ids has no entry. The
directory lives in the namespace's object space, like the term map.

| Ids in the chunk | Container | Bytes |
| --- | --- | --- |
| 1 to 1,023 | the low parts as `u16` big-endian, strictly ascending (*list*) | 2 to 2,046 |
| 1,024 to 16,384 (`BITMAP_MIN_IDS`) | a bitmap: low part `i` is bit `0x80 >> (i & 7)` of byte `i >> 3` | 2,048 (`BITMAP_BYTES`) |

The two container forms never have the same length, so the length tells
them apart, and a set of ids has exactly one encoding: the eighth id builds
the directory and the seventh last returns to direct ids; the 1,024th id of
a chunk turns its list into a bitmap and the 1,023rd last turns it back.
Containers of at most 64 bytes (32 ids) are inside their directory's
buckets; longer ones, and every bitmap, are value objects of their own.

Decoding is strict. A posting is refused when it is shorter than its count,
its count is zero, a direct posting has another number of ids than its
count, an id is zero, ids are out of order or repeated, a chunked posting is
not exactly 40 bytes or names the empty root. A container is refused when it
is empty, of odd length, longer than a bitmap, holds a low part of 16,384
or more, holds low parts out of order or repeated, or is a bitmap of fewer
than 1,024 ids (a 2,048-byte string is always read as a bitmap). A
container's chunk must name record ids (chunk numbers below 2⁵⁰, and not
id zero).

**Operations.** Adding an id to a direct posting rebuilds the term entry
(and at the eighth, builds the directory in memory); adding to a chunked
one reads the id's container (a directory lookup), puts the updated
container (`MerkleMap::put`) and writes the new count. Removing is the
mirror image: a container that empties is deleted from the directory, and
a chunked posting of eight ids reads all eight and returns to direct ids.
Membership is a directory lookup and a container probe. A lazy range from
an id seeks the directory to that id's chunk and then reads containers in
order, so cursors and leapfrog joins seek to a chunk and then inside its
container. Postings are persistent values (an `Arc` of ids, or a
directory handle), cloned in O(1) and sharing nodes across versions.

The directory handle a chunked posting decodes to carries the posting's id
count as its entry count: the term entry records ids, not chunks, and the
map needs a nonzero count only to check that a removal empties it exactly
when the count reaches zero, which a chunked posting never does (it
returns to direct ids at seven, and ids are never fewer than chunks).
Walkers that copy or verify a whole state (the streaming import, the
adoption verifier, the genesis check) count the containers' ids and
compare them with `len` instead of a directory entry count.

**Bulk building.** `PostingBuilder` takes a term's ids in order and emits
exactly the bytes and objects the persistent posting has: the first seven
ids are held, the eighth starts a `SortedTrieBuilder` for the directory,
and each chunk's container is pushed when the next chunk starts. Memory is
one chunk's low parts.

Evidence (`crates/arkiv-db/src/posting/tests.rs`, `typed/planner.rs`
unit tests): hand-written bytes of both posting forms and both container
forms; round trips of every size around the thresholds; one case per
refusal of either codec; the 7/8 and 1,023/1,024 transitions in both
directions, in memory and through a store; random histories rising to
1,102 ids (over 1,024 in one chunk: a bitmap) and falling to two, twice, in memory, through a store
and against the bulk builder, each step equal to the posting built from
its id set (the same bytes and the same objects); ranges and membership
from every chunk boundary, list and bitmap position against a `BTreeSet`;
posting cursors (driving and following, with and without a gallop step)
against the model over a list chunk, a bitmap chunk, distant chunks and the
largest ids, in memory and through a store.

## Engine integration

The engine (`crates/arkiv-db`) keeps every map in a `MerkleMap`: the
catalog, the host map, and per namespace the raw records, key bindings,
rows and terms, with a directory nested in every chunked posting. The key
encodings are the table above; values are canonical-codec bytes (raw and
host values `u32 len ‖ bytes`, key bindings a `u64` record id, rows
`RecordKey ‖ cells sorted by name`, term entries the posting, directory
entries the container, catalog entries `descriptor ‖ next_record ‖` four
`root ‖ len` handles). Catalog entries are always longer than 64 bytes and
so are value objects; rows, raw or host values and containers are value
objects when they are longer than 64 bytes; key bindings and term entries
are always in their buckets. `Posting` and `NamespaceState` answer
`encoded_len` without encoding, so an insert does not hash the maps they
hold. The state root is `digest("arkiv/state/v1",
encode(StateHeader { format 3, catalog root and length, next_namespace,
pricing, host root and length }))`. The layouts are specified in
`docs/architecture.md`; `layout.rs` unit tests show the raw and term key
orders equal the orders the engine used before (bytewise, and
`(name, type, existence first, value bytes)`).

Metering is logical and unchanged by the layout: an index insert or removal
charges two `RootUpdate`s (the posting entry, an id in a direct posting or a
container of a chunked one, and the term entry), and every posting id a
query or proof reads is one `PostingEntry`. The physical visit counts of a
read's `PhysicalTrace` follow the layout: a direct posting's ids are read
with its term entry (no visit), a chunked posting's directory nodes and
container objects are visits.

Garbage collection counts the edges of every object from its space and
bytes alone (`durable/gc.rs`, `ENGINE_GRAPH_VERSION` 2): an RLP list is a
node (its hash children and the value objects it references are strict
edges, its inline values are searched for map handles), an RLP string is a
value object (its value is searched the same way: a catalog value names
the four roots of its namespace). In a namespace space, a value of 40 bytes
whose first eight bytes read as a count of eight or more is a chunked
posting, and its last 32 bytes a speculative edge to a directory root (a
raw value, a row or a container of that length looks the same and names
nothing, which only delays deletion); direct postings and containers
reference nothing. The reachability report and the GC check walk the typed
maps with `walk_stored`, which reports nodes and value objects with their
kind, and the directories of chunked postings (`MapKind::Postings`).
The proof verifier bounds every node of a metadata path by
`max_node_len(TermKey::MAX_LEN)` and allows one more item on a path for the
value object of a value held by hash.

Every map operation takes a loader naming the map's object space and kind:
the crate's `MemoryOnly` loader for a memory engine, or an
`arkiv_db_storage::versioned::ObjectReader` for a state reopened from its
committed objects (the hidden `Engine::from_state` test aid in tests;
`DurableEngine` supplies the store context and cache). Storage errors reach the
engine's `try_` forms unchanged and poison a branch.

Evidence in `crates/arkiv-db/tests`:

- `roots.rs`: over a seeded 40-block history, every map root and the state
  root equal an independent construction over entries built by hand from a
  model: the reference construction of this crate's `tests/support`
  (included by path), postings and containers encoded by hand
  (`tests/support/postings.rs`), and a hand-encoded `StateHeader` digested
  with keccak256. Identical content reached by different histories has one
  root; old snapshots keep their roots; every logical field (owner,
  pricing, record allocator, host entry, cell value, raw value) changes the
  root. A second history of 16,400 records covers every posting form and
  transition (direct, one chunk and two, list and bitmap, seven/eight and
  1,023/1,024 in both directions, a chunk emptying), with a rolled-back
  transaction.
- `storage_faults.rs`: a state staged into an object store and reopened
  reads nothing at open, loads nodes on demand and answers every read with
  the memory engine's values, receipts and node visits (visits do not
  depend on what was loaded or cached); failed, missing and corrupt nodes
  are storage errors, never absent records or rejections; maps of one
  entry crafted with the reference (a key binding and a row from different
  states, a row with an attribute that cannot be indexed) are corrupt.
- `durable_failures.rs`: content-addressed but malformed values (a host
  blob, a row, direct ids out of order, a container of odd length, a sparse
  bitmap, a chunk no record id has) are corruption.
- `durable_gc.rs`: collection leaves exactly the objects the head reaches
  through every posting form and transition, with rows held by hash and
  shared across versions.
- `rehash.rs`: per map, the nodes a block builds that carry a hash (every
  new map root and every new node of 32 bytes or more; computing the state
  root hashes each once, plus one state-header digest), against the
  `RootUpdate`-charged entry writes times the per-update bound of the table
  above (`2L + 16 + ℓ`, and one value object where values can be held by
  hash), and the distinct objects the block stages, which a commit writes.
  Crafted deep paths, derived by hand: a 66-node key-map path (the longest
  33-byte keys allow: no sixteen keys outweigh a bucket, so nibble 65 never
  branches), where an insert at the bottom rehashes 65 nodes, its removal 65
  (restoring the earlier root) and a merge of the deepest branch 65; a
  174-node term-map path, where a record added to its spine term rehashes
  175 term nodes and two directory objects.
- `trace_regression.rs`: the physical trace of every read stopped at every
  charge, derived by hand from the bucket shapes, including chunked
  postings whose directory visits a stopped run or pull must keep.

## Durable integration and remaining work

- `DurableEngine` supplies a gated store context,
  bounded decoded-node cache, manifests, durable head and lazy historical
  snapshots over redb. `preflight_with` checks new node and value-object
  bounds before encoding/hashing; `try_stage_with` stops on work/sink failures and visits
  nested maps synchronously. Physical batch deduplication does not skip
  nested maps of another type. Weak-reference tests establish dirty-node
  release and that stored handles retain no decoded trees after reads.
  `Engine::from_state` and unbounded staging helpers remain test aids.
- The proof module composes catalog, term, row and key proofs with
  StateHeader binding for bounded complete Eq pages and ranges; every block
  header carries the state root. General point-read/proof APIs and
  other complete query profiles are separate work.
- [Engine storage measurements](engine-storage-v1-report.md) cover
  10,000 publications, lazy opens, cache sizes, isolation and incremental
  writes. Paths are stored unpacked (one byte per nibble) for simplicity;
  nodes are not size-optimized.
- The reference oracle lives in the crate's tests; the engine's tests
  include it by path.
