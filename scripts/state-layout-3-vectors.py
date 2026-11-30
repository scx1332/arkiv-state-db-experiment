#!/usr/bin/env python3
"""Root hashes of state-layout-3 maps, computed without the engine.

A second implementation of the map encoding of docs/state-trie.md (leaf
buckets, weights in branches, values by hash), written from the document
and sharing no code with the Rust crate or its test support. It prints the
table that crates/arkiv-db-trie/tests/it/vectors.rs pins: if the two
disagree, one of them does not implement the document.

    scripts/state-layout-3-vectors.py            # print the Rust table
    scripts/state-layout-3-vectors.py --objects  # also count the objects
    scripts/state-layout-3-vectors.py --postings # the posting table

The posting table is the same for term-entry values (a posting of record
ids: direct ids, or a directory of list and bitmap containers); it is
pinned by crates/arkiv-db/src/posting/vectors.rs.

Python 3 standard library only (keccak256 is implemented below).
"""

import sys

BUCKET_WEIGHT = 4096
INLINE_VALUE_MAX = 64

# --- keccak256 -------------------------------------------------------------

MASK = (1 << 64) - 1
ROUND_CONSTANTS = [
    0x0000000000000001, 0x0000000000008082, 0x800000000000808A, 0x8000000080008000,
    0x000000000000808B, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008A, 0x0000000000000088, 0x0000000080008009, 0x000000008000000A,
    0x000000008000808B, 0x800000000000008B, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800A, 0x800000008000000A,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
]
ROTATIONS = [
    [0, 36, 3, 41, 18],
    [1, 44, 10, 45, 2],
    [62, 6, 43, 15, 61],
    [28, 55, 25, 21, 56],
    [27, 20, 39, 8, 14],
]


def rotl(value, shift):
    return ((value << shift) | (value >> (64 - shift))) & MASK if shift else value


def keccak_f(a):
    for constant in ROUND_CONSTANTS:
        c = [a[x][0] ^ a[x][1] ^ a[x][2] ^ a[x][3] ^ a[x][4] for x in range(5)]
        d = [c[(x - 1) % 5] ^ rotl(c[(x + 1) % 5], 1) for x in range(5)]
        a = [[a[x][y] ^ d[x] for y in range(5)] for x in range(5)]
        b = [[0] * 5 for _ in range(5)]
        for x in range(5):
            for y in range(5):
                b[y][(2 * x + 3 * y) % 5] = rotl(a[x][y], ROTATIONS[x][y])
        a = [
            [b[x][y] ^ (~b[(x + 1) % 5][y] & MASK & b[(x + 2) % 5][y]) for y in range(5)]
            for x in range(5)
        ]
        a[0][0] ^= constant
    return a


def keccak256(data):
    rate = 136
    padded = bytearray(data)
    padded.append(0x01)
    while len(padded) % rate:
        padded.append(0)
    padded[-1] |= 0x80
    state = [[0] * 5 for _ in range(5)]
    for start in range(0, len(padded), rate):
        block = padded[start : start + rate]
        for i in range(rate // 8):
            state[i % 5][i // 5] ^= int.from_bytes(block[8 * i : 8 * i + 8], "little")
        state = keccak_f(state)
    return b"".join(state[i % 5][i // 5].to_bytes(8, "little") for i in range(4))


assert keccak256(b"").hex() == "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"

# --- RLP and hex-prefix ----------------------------------------------------


def header(base, length):
    if length <= 55:
        return bytes([base + length])
    size = length.to_bytes((length.bit_length() + 7) // 8, "big")
    return bytes([base + 55 + len(size)]) + size


def string(data):
    if len(data) == 1 and data[0] < 0x80:
        return bytes(data)
    return header(0x80, len(data)) + bytes(data)


def rlp_list(payload):
    return header(0xC0, len(payload)) + payload


def integer(value):
    return string(value.to_bytes((value.bit_length() + 7) // 8, "big"))


def hex_prefix(nibbles, flag_two):
    flag = 2 if flag_two else 0
    if len(nibbles) % 2:
        out = [((flag + 1) << 4) | nibbles[0]]
        rest = nibbles[1:]
    else:
        out = [flag << 4]
        rest = nibbles
    out.extend((rest[i] << 4) | rest[i + 1] for i in range(0, len(rest), 2))
    return bytes(out)


def unpack(data):
    out = []
    for byte in data:
        out.append(byte >> 4)
        out.append(byte & 15)
    return out


# --- the shape rule ---------------------------------------------------------


def weight(key, value):
    stored = len(value) if len(value) <= INLINE_VALUE_MAX else 32
    return len(key) + stored + 2


def reference(encoding, objects):
    """What a parent embeds; a node of 32 bytes or more is an object."""
    if len(encoding) < 32:
        return encoding
    digest = keccak256(encoding)
    objects[digest] = encoding
    return b"\xa0" + digest


def node(entries, depth, objects):
    """The encoding of the node holding `entries` (sorted (nibbles, key,
    value) triples that agree on their first `depth` nibbles)."""
    total = sum(weight(key, value) for _, key, value in entries)
    first, last = entries[0][0], entries[-1][0]
    shared = depth
    while shared < len(first) and shared < len(last) and first[shared] == last[shared]:
        shared += 1
    if len(entries) == 1 or total <= BUCKET_WEIGHT:
        payload = b""
        for nibbles, _, value in entries:
            inline = len(value) <= INLINE_VALUE_MAX
            payload += string(hex_prefix(nibbles[shared:], inline))
            if inline:
                payload += string(value)
            else:
                value_object = string(value)
                digest = keccak256(value_object)
                objects[digest] = value_object
                payload += string(digest)
        return rlp_list(string(hex_prefix(first[depth:shared], True)) + rlp_list(payload))
    payload = b""
    for nibble in range(16):
        below = [entry for entry in entries if entry[0][shared] == nibble]
        if below:
            payload += reference(node(below, shared + 1, objects), objects)
        else:
            payload += b"\x80"
    branch = rlp_list(payload + integer(total))
    if shared == depth:
        return branch
    return rlp_list(string(hex_prefix(first[depth:shared], False)) + reference(branch, objects))


EMPTY_ROOT = keccak256(b"\x80")


def root(entries):
    """(root hash, number of stored objects) of a dict of key to value."""
    if not entries:
        return EMPTY_ROOT, 0
    objects = {}
    triples = [(unpack(key), key, value) for key, value in sorted(entries.items())]
    encoding = node(triples, 0, objects)
    digest = keccak256(encoding)
    objects[digest] = encoding
    return digest, len(objects)


# --- the data sets (the same generator as tests/support: SplitMix64) --------


class Rng:
    def __init__(self, seed):
        self.state = seed

    def next(self):
        self.state = (self.state + 0x9E3779B97F4A7C15) & MASK
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & MASK
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK
        return z ^ (z >> 31)

    def below(self, bound):
        return self.next() % bound

    def bytes(self, length):
        return bytes(self.next() & 0xFF for _ in range(length))


def sequential(count, value_len):
    """8-byte big-endian counters; every value `value_len` bytes."""
    return {
        i.to_bytes(8, "big"): bytes([1 + (i + j) % 251 for j in range(value_len)])
        for i in range(count)
    }


def random_fixed(seed, count, key_len, value_len):
    rng = Rng(seed)
    out = {}
    for _ in range(count):
        key = rng.bytes(key_len)
        out[key] = rng.bytes(value_len)
    return out


def random_mixed(seed, count, key_len, max_value):
    """Values of 1 to `max_value` bytes: inline and by hash together."""
    rng = Rng(seed)
    out = {}
    for _ in range(count):
        key = rng.bytes(key_len)
        out[key] = rng.bytes(1 + rng.below(max_value))
    return out


def length_prefixed(seed, count, max_key, max_value):
    """Prefix-free keys of different lengths: a length byte, then the bytes."""
    rng = Rng(seed)
    out = {}
    for _ in range(count):
        body = rng.bytes(1 + rng.below(max_key))
        out[bytes([len(body)]) + body] = rng.bytes(1 + rng.below(max_value))
    return out


def shared_prefix(seed, count, value_len):
    """A long shared prefix, then four bytes that differ near their end."""
    rng = Rng(seed)
    out = {}
    for i in range(count):
        key = b"\xab" * 20 + ((i * 7919) & 0xFFFFFFFF).to_bytes(4, "big")
        out[key] = rng.bytes(value_len)
    return out


def boundary_values(seed, count):
    """Values of exactly 64 and 65 bytes, alternating."""
    rng = Rng(seed)
    out = {}
    for i in range(count):
        key = rng.bytes(16)
        out[key] = rng.bytes(64 + i % 2)
    return out


# name, Rust expression that builds the same set, the set
SETS = [
    ("one entry", "sequential(1, 1)", sequential(1, 1)),
    ("two entries", "sequential(2, 1)", sequential(2, 1)),
    ("one bucket", "sequential(300, 1)", sequential(300, 1)),
    ("weight exactly W", "sequential(64, 54)", sequential(64, 54)),
    ("weight W + 64", "sequential(65, 54)", sequential(65, 54)),
    ("counters", "sequential(5000, 1)", sequential(5000, 1)),
    ("random keys", "random_fixed(11, 3000, 32, 40)", random_fixed(11, 3000, 32, 40)),
    ("inline and hashed", "random_mixed(12, 2000, 32, 200)", random_mixed(12, 2000, 32, 200)),
    ("variable keys", "length_prefixed(13, 2500, 60, 130)", length_prefixed(13, 2500, 60, 130)),
    ("shared prefix", "shared_prefix(14, 4000, 65)", shared_prefix(14, 4000, 65)),
    ("values of 64 and 65", "boundary_values(15, 200)", boundary_values(15, 200)),
    ("one heavy entry", "random_fixed(16, 1, 2000, 3000)", random_fixed(16, 1, 2000, 3000)),
    ("two heavy entries", "random_fixed(17, 2, 2040, 64)", random_fixed(17, 2, 2040, 64)),
]


# --- postings ----------------------------------------------------------------

POSTING_DIRECT_MAX = 7
POSTING_CHUNK_BITS = 14
BITMAP_BYTES = 2048


def container(lows):
    """One chunk's low parts (ascending): a list below 1,024, else a bitmap."""
    if 2 * len(lows) < BITMAP_BYTES:
        return b"".join(low.to_bytes(2, "big") for low in lows)
    bitmap = bytearray(BITMAP_BYTES)
    for low in lows:
        bitmap[low >> 3] |= 0x80 >> (low & 7)
    return bytes(bitmap)


def posting(ids):
    """(term-entry value, directory objects) of a set of record ids."""
    ids = sorted(ids)
    value = len(ids).to_bytes(8, "big")
    if len(ids) <= POSTING_DIRECT_MAX:
        return value + b"".join(i.to_bytes(8, "big") for i in ids), 0
    chunks = {}
    for i in ids:
        chunks.setdefault(i >> POSTING_CHUNK_BITS, []).append(i & ((1 << POSTING_CHUNK_BITS) - 1))
    directory = {chunk.to_bytes(8, "big"): container(lows) for chunk, lows in chunks.items()}
    digest, objects = root(directory)
    return value + digest, objects


def id_run(first, count, step=1):
    return [first + step * i for i in range(count)]


def id_random(seed, count, bound):
    """`count` distinct ids in 1..=bound."""
    rng = Rng(seed)
    out = set()
    while len(out) < count:
        out.add(1 + rng.below(bound))
    return sorted(out)


# name, Rust expression that builds the same ids, the ids
POSTINGS = [
    ("one id", "run(1, 1, 1)", id_run(1, 1)),
    ("seven ids", "run(5, 7, 100_000)", id_run(5, 7, 100_000)),
    ("the largest id", "run(u64::MAX, 1, 1)", id_run(2**64 - 1, 1)),
    ("eight ids in one chunk", "run(1, 8, 1)", id_run(1, 8)),
    ("eight ids in eight chunks", "run(16_383, 8, 16_384)", id_run(16_383, 8, 16_384)),
    ("an inline list of 32 ids", "run(16_384, 32, 1)", id_run(16_384, 32)),
    ("a list of 33 ids by hash", "run(16_384, 33, 1)", id_run(16_384, 33)),
    ("the longest list", "run(1, 1_023, 16)", id_run(1, 1_023, 16)),
    ("the smallest bitmap", "run(1, 1_024, 16)", id_run(1, 1_024, 16)),
    ("a full chunk", "run(32_768, 16_384, 1)", id_run(32_768, 16_384)),
    ("chunk zero without id zero", "run(1, 16_383, 1)", id_run(1, 16_383)),
    ("a chunk boundary", "run(16_380, 8, 1)", id_run(16_380, 8)),
    ("one id in each of 600 chunks", "run(7, 600, 16_384)", id_run(7, 600, 16_384)),
    ("sparse ids", "random(21, 5_000, 1 << 40)", id_random(21, 5_000, 1 << 40)),
    ("dense ids", "random(22, 20_000, 100_000)", id_random(22, 20_000, 100_000)),
    ("lists and bitmaps", "random(23, 8_000, 131_072)", id_random(23, 8_000, 131_072)),
    ("the last chunks", "run(u64::MAX - 40_000, 2_000, 20)", id_run(2**64 - 1 - 40_000, 2_000, 20)),
]


def postings_main():
    assert container(id_run(0, 1_023)) == b"".join(i.to_bytes(2, "big") for i in range(1_023))
    assert len(container(id_run(0, 1_024))) == BITMAP_BYTES
    for name, expression, ids in POSTINGS:
        value, objects = posting(ids)
        print(f'    ("{name}", || {expression}, "{value.hex()}", {objects}),')


def main():
    if "--postings" in sys.argv:
        return postings_main()
    assert sum(weight(k, v) for k, v in sequential(64, 54).items()) == BUCKET_WEIGHT
    count_objects = "--objects" in sys.argv
    for name, expression, entries in SETS:
        digest, objects = root(entries)
        suffix = f"  // {len(entries)} entries, {objects} objects" if count_objects else ""
        print(f'    ("{name}", || {expression}, "{digest.hex()}"),{suffix}')


if __name__ == "__main__":
    main()
