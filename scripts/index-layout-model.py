#!/usr/bin/env python3
"""A model of the objects one block writes under different index layouts.

It does not run the engine. It builds the key sets of one namespace for
records shaped like golem-db's load scenario (the same shape as the
diagnostic test `the_maps_a_load_benchmark_block_writes_to` in
`crates/arkiv-db/tests/it/rehash.rs`), and counts the objects and bytes
that a block of 17 creates would stage under:

  current   the state layout of today: Ethereum MPT nodes, a nested posting
            map (record id -> 01) in every term leaf
  buckets   leaf buckets: a subtree with at most K entries is one node
  chunks    chunked postings: a term's record ids as containers of 2^c ids
            under a directory keyed by the chunk number
  both      the two together (docs/proposals/2026-11-29-state-layout-3.md)

The "current" numbers are the calibration: they should agree with what the
engine stages, which the diagnostic test prints.

Usage: scripts/index-layout-model.py [--records 136000] [--blocks 20]
"""

import argparse
import bisect
import random
from dataclasses import dataclass

CREATES = 17
STR, U64 = 0x0A, 0x04  # type ids; only their being constant matters


# ---------------------------------------------------------------- workload


def zipf_table(cardinality):
    total, table = 0.0, []
    for rank in range(cardinality):
        total += 1.0 / (rank + 1)
        table.append(total)
    return table


def zipf(rng, table):
    pick = rng.random() * table[-1]
    return min(bisect.bisect_left(table, pick), len(table) - 1)


def text(prefix, rank, length):
    return f"{prefix}{rank:0{length - len(prefix)}d}".encode()


def term_key(name, tag, value):
    """`bytes0(name) ‖ tag ‖ 00` or `bytes0(name) ‖ tag ‖ 01 ‖ value`."""
    key = name + b"\x00" + bytes([tag])
    if value is None:
        return key + b"\x00"
    if tag == STR:
        return key + b"\x01" + bytes(byte + 1 for byte in value) + b"\x00"
    return key + b"\x01" + value


class Workload:
    def __init__(self, seed):
        self.rng = random.Random(seed)
        self.project = zipf_table(50)
        self.wide = zipf_table(10_000)
        self.next = 0

    def record(self):
        """(record id, record key, row bytes, term keys)."""
        rng = self.rng
        self.next += 1
        number = self.next
        cells = [
            (b"project", STR, text("p", zipf(rng, self.project), 16)),
            (b"entityType", STR, text("t", rng.randrange(10), 12)),
            (b"id", STR, text("i", number, 36)),
            (b"created", U64, (1_700_000_000_000 + number).to_bytes(8, "big")),
            (b"status", STR, text("s", rng.randrange(4), 8)),
            (b"ref", STR, text("r", zipf(rng, self.wide), 64)),
            (b"owner", STR, text("o", zipf(rng, self.wide), 40)),
            (b"expiresAt", U64, rng.randrange(1_000_000).to_bytes(8, "big")),
        ]
        payload = rng.randrange(1024, 4097)
        row = 33 + sum(len(name) + len(value) + 4 for name, _, value in cells)
        row += len(b"payload") + payload + 6
        terms = []
        for name, tag, value in cells:
            terms.append(term_key(name, tag, None))
            terms.append(term_key(name, tag, value))
        return number, b"\x20" + rng.randbytes(32), row, terms


# ---------------------------------------------------------------- encoding sizes


def rlp_str(length, small_single=False):
    """Bytes of an RLP string item of `length` bytes."""
    if length == 1 and small_single:
        return 1
    if length < 56:
        return 1 + length
    return 1 + (length.bit_length() + 7) // 8 + length


def rlp_list(payload):
    if payload < 56:
        return 1 + payload
    return 1 + (payload.bit_length() + 7) // 8 + payload


def hp(nibbles):
    """A hex-prefix path of `nibbles` nibbles as an RLP item."""
    length = 1 + nibbles // 2
    return rlp_str(length, small_single=True)


def ref(size):
    """What a parent embeds for a child of `size` bytes."""
    return size if size < 32 else 33


def nibble(key, index):
    byte = key[index >> 1]
    return byte >> 4 if index & 1 == 0 else byte & 15


def common_nibbles(first, last, start):
    """Nibbles shared by `first` and `last` from nibble `start` on."""
    limit = min(len(first), len(last)) * 2
    index = start
    while index < limit and nibble(first, index) == nibble(last, index):
        index += 1
    return index - start


@dataclass
class Layout:
    """How one map is shaped. `bucket = 0` is the Ethereum MPT of today."""

    bucket: int = 0  # most entries of a subtree stored as one node
    weight: int = 0  # or: most bytes of entries (key ‖ value) in one node
    inline_value: int = 0  # values up to this size stay in a bucket

    @property
    def bucketed(self):
        return bool(self.bucket or self.weight)


@dataclass
class Count:
    objects: int = 0
    bytes: int = 0

    def add(self, size, objects=1):
        self.objects += objects
        self.bytes += size

    def __iadd__(self, other):
        self.objects += other.objects
        self.bytes += other.bytes
        return self


class Trie:
    """The shape of one map over sorted keys, for counting touched nodes.

    `value(index)` is the size in bytes of an entry's value. Sizes follow
    the node encodings; they are a model of the bytes, close enough to
    decide what is an object (32 bytes or more) and how large it is.
    """

    def __init__(self, keys, value, layout):
        self.keys = keys
        self.value = value
        self.layout = layout

    def count(self, touched):
        """Objects on the paths of the `touched` key indexes (sorted)."""
        total = Count()
        if not self.keys:
            return total
        size = self.node(0, len(self.keys), 0, touched, total)
        if size < 32:
            total.add(size)  # the root is an object whatever its size
        return total

    def child_ranges(self, lo, hi, depth):
        keys, position = self.keys, lo
        while position < hi:
            digit = nibble(keys[position], depth)
            end = bisect.bisect_right(
                keys, digit, position, hi, key=lambda key: nibble(key, depth)
            )
            yield position, end
            position = end

    def stored_value(self, index):
        """Bytes an entry's value takes in a bucket: itself, or its hash."""
        value = self.value(index)
        return value if value <= self.layout.inline_value else 33

    def is_bucket(self, lo, hi):
        """Whether the entries keys[lo:hi] are stored as one node. The
        rule looks at the entries alone (their number, or the bytes of
        their whole keys and stored values), never at where they sit."""
        layout, count = self.layout, hi - lo
        if not layout.bucketed:
            return False
        if count == 1:
            return True
        if layout.bucket:
            return count <= layout.bucket
        if count * 4 > layout.weight:
            return False
        weight = 0
        for index in range(lo, hi):
            weight += len(self.keys[index]) + self.stored_value(index) + 2
            if weight > layout.weight:
                return False
        return True

    def node(self, lo, hi, depth, touched, total):
        """Encoded size of the node over keys[lo:hi], which share `depth`
        nibbles. Counts it, and the touched nodes below it, into `total`
        when `touched` (indexes within lo..hi) is not empty."""
        keys, layout = self.keys, self.layout
        count = hi - lo
        if count == 1 and not layout.bucketed:
            size = rlp_list(
                hp(len(keys[lo]) * 2 - depth) + rlp_str(self.value(lo), True)
            )
            if touched and size >= 32:
                total.add(size)
            return size
        if self.is_bucket(lo, hi):
            shared = common_nibbles(keys[lo], keys[hi - 1], depth) if count > 1 else 0
            payload = 0
            for index in range(lo, hi):
                value = self.value(index)
                payload += hp(len(keys[index]) * 2 - depth - shared)
                if value <= layout.inline_value:
                    payload += rlp_str(value, True)
                else:
                    payload += 33
            size = rlp_list(hp(shared) + rlp_list(payload))
            if touched:
                if size >= 32:
                    total.add(size)
                for index in touched:
                    value = self.value(index)
                    if value > layout.inline_value:
                        total.add(value)  # the value is an object of its own
            return size
        if not touched and count > 7 and not layout.bucketed:
            return 33  # more than 7 entries never encode under 32 bytes
        shared = common_nibbles(keys[lo], keys[hi - 1], depth)
        at = depth + shared
        payload = 1 + (4 if layout.bucketed else 0)  # empty value, or the weight
        children = 0
        for start, end in self.child_ranges(lo, hi, at):
            left = bisect.bisect_left(touched, start)
            right = bisect.bisect_left(touched, end)
            below = touched[left:right]
            if not below and end - start > 7:
                payload += 33
            else:
                payload += ref(self.node(start, end, at + 1, below, total))
            children += 1
        payload += 16 - children
        branch = rlp_list(payload)
        if touched and branch >= 32:
            total.add(branch)
        if not shared:
            return branch
        extension = rlp_list(hp(shared) + ref(branch))
        if touched and extension >= 32:
            total.add(extension)
        return extension


# ---------------------------------------------------------------- postings


def id_key(number):
    return number.to_bytes(8, "big")


class IdKeys:
    """Sorted record ids (or chunk numbers) as 8-byte keys, made on use."""

    def __init__(self, ids):
        self.ids = ids

    def __len__(self):
        return len(self.ids)

    def __getitem__(self, index):
        return self.ids[index].to_bytes(8, "big")


class TriePostings:
    """A posting map of today: record id -> 01, as a map of its own."""

    def __init__(self, layout):
        self.layout = layout

    def term_value(self, ids):
        return 40  # root ‖ len

    def count(self, ids, new):
        touched = list(range(len(ids) - new, len(ids)))
        return Trie(IdKeys(ids), lambda _: 1, self.layout).count(touched)


class ChunkPostings:
    """Record ids as containers of 2^bits ids under a directory.

    A container is the sorted 16-bit low parts of its ids, or a bitmap of
    2^bits bits, whichever is smaller. The directory is a map from the
    chunk number to the container, shaped by `layout`; a directory whose
    root node is at most `embed` bytes lives in the term leaf, after the
    8-byte entry count and a one-byte form tag.
    """

    def __init__(self, bits, layout, embed):
        self.bits = bits
        self.layout = layout
        self.embed = embed

    def chunks(self, ids):
        """[(chunk number, ids in it)], ids being sorted."""
        out, position = [], 0
        while position < len(ids):
            chunk = ids[position] >> self.bits
            end = bisect.bisect_left(ids, (chunk + 1) << self.bits, position)
            out.append((chunk, end - position))
            position = end
        return out

    def container(self, members):
        return min(2 * members, (1 << self.bits) // 8)

    def directory(self, ids):
        chunks = self.chunks(ids)
        keys = IdKeys([chunk for chunk, _ in chunks])
        sizes = [self.container(members) for _, members in chunks]
        return Trie(keys, lambda index: sizes[index], self.layout), chunks

    def root_size(self, ids):
        if len(ids) > 4 * max(self.embed, 1):
            return 1 << 20
        trie, _ = self.directory(ids)
        return trie.node(0, len(trie.keys), 0, [], Count())

    def term_value(self, ids):
        size = self.root_size(ids)
        return 9 + (size if size <= self.embed else 32)

    def count(self, ids, new):
        trie, chunks = self.directory(ids)
        first_new = ids[len(ids) - new] >> self.bits
        touched = [i for i, (chunk, _) in enumerate(chunks) if chunk >= first_new]
        if self.root_size(ids) <= self.embed:
            return Count()  # the whole posting is bytes of the term leaf
        return trie.count(touched)


class DirectPostings(ChunkPostings):
    """Chunked postings whose smallest sets need no directory at all: a
    posting of at most `direct` ids is the ids themselves (8 bytes each)
    in the term entry, after the 8-byte entry count. A larger posting is a
    directory whose root is always an object (nothing is embedded)."""

    def __init__(self, bits, layout, direct):
        super().__init__(bits, layout, 0)
        self.direct = direct

    def term_value(self, ids):
        return 8 + 8 * len(ids) if len(ids) <= self.direct else 40

    def count(self, ids, new):
        if len(ids) <= self.direct:
            return Count()
        trie, chunks = self.directory(ids)
        first_new = ids[len(ids) - new] >> self.bits
        touched = [i for i, (chunk, _) in enumerate(chunks) if chunk >= first_new]
        return trie.count(touched)


# ---------------------------------------------------------------- one namespace


class Namespace:
    def __init__(self):
        self.keys = []  # record keys, sorted
        self.rows = []  # row sizes by record id - 1
        self.terms = {}  # term key -> [record ids]
        self.term_keys = []  # sorted

    def fill(self, workload, records):
        keys = []
        for _ in range(records):
            number, key, row, terms = workload.record()
            keys.append(key)
            self.rows.append(row)
            for term in terms:
                self.terms.setdefault(term, []).append(number)
        self.keys = sorted(self.keys + keys)
        self.term_keys = sorted(self.terms)

    def block(self, workload, models):
        """Adds one block of creates; returns {model: {map: Count}}."""
        new_keys, touched_terms = [], {}
        for _ in range(CREATES):
            number, key, row, terms = workload.record()
            bisect.insort(self.keys, key)
            new_keys.append(key)
            self.rows.append(row)
            for term in terms:
                ids = self.terms.get(term)
                if ids is None:
                    ids = self.terms[term] = []
                    bisect.insort(self.term_keys, term)
                ids.append(number)
                touched_terms[term] = touched_terms.get(term, 0) + 1
        key_touched = sorted(bisect.bisect_left(self.keys, key) for key in new_keys)
        row_keys = IdKeys(range(1, len(self.rows) + 1))
        row_touched = list(range(len(self.rows) - CREATES, len(self.rows)))
        term_touched = sorted(
            bisect.bisect_left(self.term_keys, term) for term in touched_terms
        )
        out = {}
        for name, (layout, postings) in models.items():
            counts = {}
            counts["Key bindings"] = Trie(self.keys, lambda _: 8, layout).count(
                key_touched
            )
            counts["Rows"] = Trie(
                row_keys, lambda index: self.rows[index], layout
            ).count(row_touched)
            memo = {}

            def term_value(index, postings=postings, memo=memo):
                if index not in memo:
                    memo[index] = postings.term_value(
                        self.terms[self.term_keys[index]]
                    )
                return memo[index]

            counts["Terms"] = Trie(self.term_keys, term_value, layout).count(
                term_touched
            )
            posted, seen = Count(), set()
            for term, new in touched_terms.items():
                ids = self.terms[term]
                # Objects are addressed by content, so equal postings (the
                # existence terms of attributes every record has, the
                # one-entry postings of one record) are stored once.
                same = (len(ids), ids[0], ids[-1], sum(ids))
                if same in seen:
                    continue
                seen.add(same)
                posted += postings.count(ids, new)
            counts["Postings"] = posted
            out[name] = counts
        return out


MAPS = ["Terms", "Postings", "Key bindings", "Rows"]


INLINE = 64  # values up to this size stay in a bucket
EMBED = INLINE - 9  # so a term leaf with an embedded posting stays inline


def models():
    mpt = Layout()
    out = {"current": (mpt, TriePostings(mpt))}
    layout = Layout(weight=4096, inline_value=INLINE)
    out["buckets W=4096"] = (layout, TriePostings(layout))
    out["chunks c=14"] = (mpt, ChunkPostings(14, mpt, 31))
    for weight, bits in ((2048, 14), (4096, 12), (4096, 14), (4096, 16), (8192, 14)):
        layout = Layout(weight=weight, inline_value=INLINE)
        out[f"both W={weight} c={bits}"] = (
            layout,
            ChunkPostings(bits, layout, EMBED),
        )
    layout = Layout(weight=4096, inline_value=INLINE)
    for direct in (4, 7):
        out[f"both W=4096 c=14 direct={direct}"] = (layout, DirectPostings(14, layout, direct))
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--records", type=int, nargs="+", default=[136_000])
    parser.add_argument("--blocks", type=int, default=20)
    parser.add_argument("--seed", type=int, default=6)
    parser.add_argument("--only", help="models whose name contains this")
    arguments = parser.parse_args()

    chosen = {
        name: model
        for name, model in models().items()
        if not arguments.only or arguments.only in name or name == "current"
    }
    workload, namespace, filled = Workload(arguments.seed), Namespace(), 0
    for target in arguments.records:
        namespace.fill(workload, target - filled)
        filled = target
        totals = {name: {m: Count() for m in MAPS} for name in chosen}
        for _ in range(arguments.blocks):
            for name, counts in namespace.block(workload, chosen).items():
                for which, count in counts.items():
                    totals[name][which] += count
            filled += CREATES
        print(f"\nAt {target:,} records, per block of {CREATES} creates")
        header = "| Layout | Objects | KiB | " + " | ".join(MAPS) + " |"
        print(header)
        print("| --- | ---: | ---: | " + " | ".join("---:" for _ in MAPS) + " |")
        for name, counts in totals.items():
            objects = sum(c.objects for c in counts.values()) / arguments.blocks
            size = sum(c.bytes for c in counts.values()) / arguments.blocks / 1024
            cells = " | ".join(
                f"{counts[m].objects / arguments.blocks:.0f} "
                f"({counts[m].bytes / arguments.blocks / 1024:.0f} KiB)"
                for m in MAPS
            )
            print(f"| {name} | {objects:.0f} | {size:.0f} | {cells} |")


if __name__ == "__main__":
    main()
