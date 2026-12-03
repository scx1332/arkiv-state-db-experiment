#!/usr/bin/env python3
"""Read-only differential check: the same reads at one block on two nodes of
one chain (a build under test and a reference build) must answer the same.

    python3 -I diffcheck.py NODE_URL REFERENCE_URL PARAMS.json [--quick | --counts]

Sends `arkiv_query`, `arkiv_getEntityCount` and `arkiv_getEntity` only: no
transaction, no key. PARAMS.json is build_params.py's output (the Sourcify v4
value pools). Prints every case with both latencies, `DIFFERENT` for answers
that differ, `ERRORS DIFFER` for refusals with different codes, and the
cases only one node answered (expected where one build can afford a read the
other refuses). Cursors are compared by presence: a cursor is a node's own
token.
"""
import json, random, sys, time, urllib.request

ARGS = [a for a in sys.argv[1:] if not a.startswith("--")]
if len(ARGS) != 3:
    sys.exit(__doc__)
F, M, PARAMS = ARGS


def rpc(url, method, params, timeout=120):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, body, {"Content-Type": "application/json", "User-Agent": "read-check"})
    t = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read()
    except urllib.error.HTTPError as e:
        raw = e.read()
    return json.loads(raw), (time.perf_counter() - t) * 1000


def main():
    quick = "--quick" in sys.argv
    p = json.load(open(PARAMS))
    freq = {k: v for k, v in p["frequency"].items()}
    rng = random.Random(7)

    def term(name, low, high, n):
        rows = [v for v, c in freq[name] if low <= c <= high]
        rng.shuffle(rows)
        return rows[:n]

    head, _ = rpc(F, "arkiv_query", ["language = str('Fe')", {"limit": 1}])
    block = head["result"]["blockNumber"]
    print("block", block)
    cases = []
    sizes = [(50, 400, 2), (500, 3000, 3), (3000, 30000, 3)] if not quick else [(500, 3000, 1)]
    for low, high, n in sizes:
        for v in term("compilerversion", low, high, n):
            f = f"compilerversion = str('{v}')"
            for order in ("verifiedat:u64 DESC", "verifiedat:u64 ASC", "name:str ASC", "name:str DESC",
                          "blocknumber:u64 DESC", "matchid:u64 ASC", "nosuch:u64 DESC"):
                for opts in ({"limit": 20}, {"limit": 7, "offset": 33}):
                    cases.append(("arkiv_query", [f + " ORDER BY " + order, dict(opts, atBlock=block)]))
            cases.append(("arkiv_query", [f + " AND optimizer = true ORDER BY verifiedat:u64 DESC",
                                          {"limit": 20, "atBlock": block}]))
            cases.append(("arkiv_query", [f + " AND verifiedat >= u64(1700000000) ORDER BY verifiedat:u64 ASC",
                                          {"limit": 20, "atBlock": block}]))
            cases.append(("arkiv_query", [f"({f} OR language = str('Vyper')) ORDER BY verifiedat:u64 DESC",
                                          {"limit": 20, "atBlock": block, "select": {"attributes": True}}]))
            cases.append(("arkiv_query", [f, {"limit": 50, "atBlock": block}]))
    # Sorts fetch-and-sort refuses: only the new build may answer them.
    big = [("arkiv_query", ["language = str('Solidity') ORDER BY verifiedat:u64 DESC", {"limit": 20, "atBlock": block}]),
           ("arkiv_query", ["language = str('Vyper') ORDER BY verifiedat:u64 DESC", {"limit": 20, "atBlock": block}]),
           ("arkiv_query", ["language = str('Vyper') ORDER BY verifiedat:u64 ASC", {"limit": 20, "atBlock": block}])]
    # Range pages (the re-plan) and entity reads (by key).
    for low in (1000, 250000, 4000000):
        for width in (50, 5000, 300000):
            q = f"matchid >= u64({low}) AND matchid < u64({low + width})"
            cases.append(("arkiv_query", [q, {"limit": 100, "atBlock": block}]))
            cases.append(("arkiv_getEntityCount", [{"query": q, "block": int(block, 16)}]))
    # Counts: one posting, AND of postings (set operations), a negated literal, OR.
    counts = []
    at = int(block, 16)
    for low, high, n in sizes:
        for v in term("compilerversion", low, high, n):
            f = f"compilerversion = str('{v}')"
            for q in (f, f + " AND optimizer = true", f + " AND language = str('Solidity')",
                      f + " AND language != str('Solidity')", f + " AND evmversion = str('paris')",
                      f + " AND match = str('exact_match') AND optimizer = true",
                      f"({f} OR language = str('Vyper'))", f"({f} OR language = str('Vyper')) AND optimizer = true"):
                counts.append(("arkiv_getEntityCount", [{"query": q, "block": at}]))
    for q in ("language = str('Solidity') AND optimizer = true",
              "language = str('Solidity') AND evmversion = str('paris')",
              "language = str('Solidity') AND evmversion = str('paris') AND optimizer = true",
              "arkiv.schema = str('sourcify.v4.contract') AND language = str('Vyper')",
              "arkiv.schema = str('sourcify.v4.contract') AND language != str('Solidity')",
              "optimizer = true AND evmversion != str('paris')",
              "language = str('Solidity')", "optimizer = true"):
        counts.append(("arkiv_getEntityCount", [{"query": q, "block": at}]))
    cases += counts
    if "--counts" in sys.argv:
        cases, big = counts, []
    keys = []
    same = different = refused_both = 0
    newly = []
    for method, params in cases + big:
        a, ms_a = rpc(F, method, params)
        b, ms_b = rpc(M, method, params)
        ra, rb = a.get("result"), b.get("result")
        # A cursor is a node's own token: only its presence is compared.
        for r in (ra, rb):
            if isinstance(r, dict) and "cursor" in r:
                r["cursor"] = bool(r["cursor"])
        label = json.dumps(params)[:150]
        if ra is not None and rb is not None:
            if ra == rb:
                same += 1
            else:
                different += 1
                print("DIFFERENT", method, label)
                print("   node:     ", json.dumps(ra)[:400])
                print("   reference:", json.dumps(rb)[:400])
            if method == "arkiv_query" and len(keys) < 40:
                for e in ra.get("entities", ra.get("data", []))[:2]:
                    k = e.get("key") if isinstance(e, dict) else e
                    if k:
                        keys.append(k)
        elif ra is None and rb is None:
            refused_both += 1
            ea, eb = a.get("error", {}), b.get("error", {})
            if ea.get("code") != eb.get("code"):
                print("ERRORS DIFFER", label, "|", json.dumps(ea)[:200], "|", json.dumps(eb)[:200])
        else:
            newly.append((label, "node" if ra is not None else "reference", round(ms_a), round(ms_b),
                          json.dumps((a if ra is None else b).get("error"))[:160]))
        print(f"   {ms_a:8.1f} ms node {ms_b:8.1f} ms reference  {label[:110]}")
    for key in keys:
        a, _ = rpc(F, "arkiv_getEntity", [key])
        b, _ = rpc(M, "arkiv_getEntity", [key])
        if a.get("result") == b.get("result") and a.get("result") is not None:
            same += 1
        else:
            different += 1
            print("DIFFERENT getEntity", key, json.dumps(a)[:200], json.dumps(b)[:200])
    a, _ = rpc(F, "arkiv_getEntity", ["0x" + "00" * 32])
    b, _ = rpc(M, "arkiv_getEntity", ["0x" + "00" * 32])
    print("missing entity:", json.dumps(a)[:160], "|", json.dumps(b)[:160])
    print(f"\nsame {same}, different {different}, refused by both {refused_both}, answered by one only {len(newly)}")
    for row in newly:
        print("   one only:", row)


if __name__ == "__main__":
    main()
