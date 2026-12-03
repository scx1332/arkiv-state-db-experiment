#!/usr/bin/env python3
"""Read-only query load for a node holding the Sourcify v4 dataset.

    python3 -I load.py --url http://127.0.0.1:9510/ --params params.json \
        --log client.jsonl --phase NAME --duration 600 --concurrency 4 \
        --rate 200 [--popularity zipf|uniform] [--mix class=weight,...] [--seed N]

Sends no transactions and uses no key. Every HTTP call is one line in the log:
    {"t": unix seconds at the end, "phase", "class", "call", "method", "q",
     "ms", "bytes", "rows", "err", "flow"}
`class` is the kind of user action (one action may make several calls, which
share `flow`). Values come from params.json (build_params.py); entity keys for
getEntity are learned from the node's own answers, since the node derives keys
from its own owner.
"""
import argparse
import bisect
import http.client
import itertools
import json
import random
import threading
import time
import urllib.parse

ATTRS = {"key": True, "attributes": True}


class Client:
    def __init__(self, url):
        self.url = urllib.parse.urlparse(url)
        self.conn = None

    def post(self, path, body, timeout=120):
        data = json.dumps(body).encode()
        for attempt in (0, 1):
            try:
                if self.conn is None:
                    self.conn = http.client.HTTPConnection(self.url.hostname, self.url.port, timeout=timeout)
                self.conn.request("POST", path, data, {"Content-Type": "application/json"})
                response = self.conn.getresponse()
                raw = response.read()
                return response.status, raw
            except (http.client.HTTPException, OSError):
                self.conn = None
                if attempt:
                    raise
        raise RuntimeError("unreachable")


class Load:
    def __init__(self, args):
        self.args = args
        params = json.load(open(args.params))
        self.contracts = params["pools"]["contract"]
        self.hashes = {k: params["pools"][k] for k in ("code", "source", "compilation")}
        self.freq = {name: [(v, c) for v, c in rows] for name, rows in params["frequency"].items()}
        rng = random.Random(args.seed)
        # Fixed popularity order per pool: index 0 is the most popular item.
        self.order = {name: rng.sample(range(len(pool)), len(pool)) for name, pool in
                      [("contract", self.contracts)] + list(self.hashes.items())}
        self.cdf = {}
        self.keys = []          # entity keys learned from answers
        self.keys_lock = threading.Lock()
        self.log_lock = threading.Lock()
        self.log = open(args.log, "a", buffering=1 << 16)
        self.flow = itertools.count(1)
        self.height = None
        self.height_at = 0.0
        self.tokens = threading.Semaphore(0)
        self.stop_at = time.time() + args.duration
        self.counts = {}

    # ---- value selection -------------------------------------------------
    def pick(self, rng, name, pool):
        n = len(pool)
        if self.args.popularity == "uniform":
            return pool[rng.randrange(n)]
        cdf = self.cdf.get(n)
        if cdf is None:
            total, cdf = 0.0, []
            for rank in range(1, n + 1):
                total += 1.0 / rank
                cdf.append(total)
            self.cdf[n] = cdf
        rank = bisect.bisect_left(cdf, rng.random() * cdf[-1])
        return pool[self.order[name][min(rank, n - 1)]]

    def contract(self, rng):
        return self.pick(rng, "contract", self.contracts)

    def term(self, rng, name, low, high):
        """A value of `name` whose estimated frequency is within [low, high]."""
        rows = [v for v, c in self.freq[name] if low <= c <= high]
        return rng.choice(rows) if rows else None

    def learn(self, keys):
        with self.keys_lock:
            self.keys.extend(keys)
            if len(self.keys) > 400_000:
                del self.keys[: len(self.keys) - 300_000]

    # ---- calls -----------------------------------------------------------
    def call(self, client, cls, flow, name, method, params, q):
        t = time.perf_counter()
        err, rows, size, result = None, None, 0, None
        try:
            if method.startswith("/"):
                status, raw = client.post(method, params)
                size = len(raw)
                if status != 200:
                    err = f"http {status}: {raw[:120].decode(errors='replace')}"
            else:
                status, raw = client.post("/", {"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
                size = len(raw)
                reply = json.loads(raw)
                if "error" in reply:
                    err = f"{reply['error'].get('code')} {reply['error'].get('message', '')[:120]}"
                else:
                    result = reply["result"]
                    if isinstance(result, dict) and "data" in result:
                        rows = len(result["data"])
                    elif isinstance(result, dict) and "key" in result:
                        rows = 1
                    elif isinstance(result, int):
                        rows = result
                    elif result is None:
                        rows = 0
        except Exception as error:  # noqa: BLE001 - recorded
            err = f"client: {type(error).__name__}: {error}"[:160]
        ms = (time.perf_counter() - t) * 1000
        line = json.dumps({"t": round(time.time(), 3), "phase": self.args.phase, "class": cls, "call": name,
                           "method": method, "q": q, "ms": round(ms, 3), "bytes": size, "rows": rows,
                           "err": err, "flow": flow}, separators=(",", ":"))
        with self.log_lock:
            self.log.write(line + "\n")
            self.counts[cls] = self.counts.get(cls, 0) + 1
        return result

    def query(self, client, cls, flow, name, q, limit=50, select=None, **more):
        options = {"limit": limit, **more}
        if select is not None:
            options["select"] = select
        return self.call(client, cls, flow, name, "arkiv_query", [q, options], q)

    def count(self, client, cls, flow, name, q):
        return self.call(client, cls, flow, name, "arkiv_getEntityCount", [{"query": q}], q)

    def get(self, client, cls, flow, name, key):
        return self.call(client, cls, flow, name, "arkiv_getEntity", [key], key)

    @staticmethod
    def attributes(entity):
        return {a["name"]: a["value"] for a in entity.get("attributes", [])}

    # ---- user actions ----------------------------------------------------
    def a_contract_by_address(self, c, rng, flow):
        x = self.contract(rng)
        r = self.query(c, "contract_by_address", flow, "query",
                       f"chainid = u64({int(x['chainid'], 16)}) AND address = addr({x['address']})", 2, ATTRS)
        if r and r["data"]:
            self.learn([e["key"] for e in r["data"]])
        return r

    def a_contract_flow(self, c, rng, flow):
        x = self.contract(rng)
        r = self.query(c, "contract_flow", flow, "query", f"address = addr({x['address']})", 2, ATTRS)
        if not r or not r["data"]:
            return
        attrs = self.attributes(r["data"][0])
        refs = [attrs[n] for n in ("compilationref", "runtimecoderef", "creationcoderef") if n in attrs]
        self.learn([r["data"][0]["key"]] + refs)
        for n in ("compilationref", "runtimecoderef", "creationcoderef"):
            if n in attrs:
                self.get(c, "contract_flow", flow, n, attrs[n])

    def a_by_hash(self, c, rng, flow):
        kind = rng.choice(["code", "code", "source", "compilation"])
        h = self.pick(rng, kind, self.hashes[kind])
        r = self.query(c, f"{kind}_by_hash", flow, "query",
                       f"arkiv.schema = str('sourcify.v4.{kind}') AND hash = bytes32({h})", 1, ATTRS)
        if r and r["data"]:
            self.learn([r["data"][0]["key"]])

    def a_same_code(self, c, rng, flow):
        x = self.contract(rng)
        self.query(c, "contracts_same_code", flow, "query", f"runtimecodehash = bytes32({x['runtimecodehash']})", 50)

    def a_by_deployer(self, c, rng, flow):
        x = self.contract(rng)
        if "deployer" in x:
            self.query(c, "by_deployer", flow, "query", f"deployer = addr({x['deployer']})", 50, ATTRS)

    def a_by_name(self, c, rng, flow):
        x = self.contract(rng)
        name = x.get("name", "").replace("\\", "").replace("'", "")
        if not name:
            return
        self.count(c, "by_name", flow, "count", f"name = str('{name}')")
        self.query(c, "by_name", flow, "page", f"name = str('{name}')", 50)

    def a_get_entity(self, c, rng, flow):
        with self.keys_lock:
            if not self.keys:
                key = None
            elif self.args.popularity == "uniform":
                key = self.keys[rng.randrange(len(self.keys))]
            else:  # recent keys are the popular ones
                key = self.keys[-1 - min(len(self.keys) - 1, int(rng.paretovariate(1.0)) - 1)]
        if key is None:
            return self.a_contract_by_address(c, rng, flow)
        self.get(c, "get_entity", flow, "get", key)

    def a_count_term(self, c, rng, flow):
        name = rng.choice(["language", "evmversion", "compilerversion", "match", "optimizerruns"])
        value, _ = rng.choice(self.freq[name])
        literal = f"i32({value})" if name == "optimizerruns" else f"str('{value}')"
        self.count(c, "count_term", flow, name, f"{name} = {literal}")

    def a_count_and(self, c, rng, flow):
        shape = rng.randrange(4)
        if shape == 0:
            v = self.term(rng, "compilerversion", 1_000, 10**9)
            e = rng.choice(self.freq["evmversion"])[0]
            q = f"compilerversion = str('{v}') AND evmversion = str('{e}')"
        elif shape == 1:
            e = rng.choice(self.freq["evmversion"])[0]
            q = f"language = str('Vyper') AND evmversion = str('{e}')"
        elif shape == 2:
            v = self.term(rng, "compilerversion", 1_000, 10**9)
            q = f"compilerversion = str('{v}') AND match = str('exact_match') AND optimizer = true"
        else:
            x = self.contract(rng)
            v = x.get("compilerversion", "")
            name = x.get("name", "").replace("\\", "").replace("'", "")
            q = f"name = str('{name}') AND compilerversion = str('{v}')"
        self.count(c, "count_and", flow, f"shape{shape}", q)

    def a_range_matchid(self, c, rng, flow):
        x = self.contract(rng)
        lo = int(x["matchid"], 16)
        width = rng.choice([50, 50, 5_000, 5_000, 500_000])
        q = f"matchid >= u64({lo}) AND matchid < u64({lo + width})"
        self.count(c, "range_matchid", flow, f"count{width}", q)
        r = self.query(c, "range_matchid", flow, f"page{width}", q, 100, ATTRS if width == 50 else None)
        if r and r["data"]:
            self.learn([e["key"] for e in r["data"][:20]])

    def a_range_block(self, c, rng, flow):
        x = self.contract(rng)
        lo = int(x["blocknumber"], 16)
        width = rng.choice([100, 10_000])
        self.query(c, "range_blocknumber", flow, f"page{width}",
                   f"blocknumber >= u64({lo}) AND blocknumber < u64({lo + width})", 50, ATTRS)

    def a_range_verifiedat(self, c, rng, flow):
        x = self.contract(rng)
        lo = int(x["verifiedat"], 16)
        width = rng.choice([3_600, 86_400])
        self.count(c, "range_verifiedat", flow, f"count{width}",
                   f"verifiedat >= u64({lo}) AND verifiedat < u64({lo + width})")

    def a_page_walk(self, c, rng, flow):
        v = self.term(rng, "compilerversion", 500, 200_000)
        q = f"compilerversion = str('{v}')"
        r = self.query(c, "page_walk", flow, "page1", q, 50, ATTRS)
        page = 1
        while r and r.get("cursor") and page < 8:
            page += 1
            r = self.query(c, "page_walk", flow, f"page{page}", q, 50, ATTRS,
                           cursor=r["cursor"], atBlock=r["blockNumber"])

    def a_order_by(self, c, rng, flow):
        v = self.term(rng, "compilerversion", 500, 30_000)
        self.query(c, "order_by", flow, "sorted", f"compilerversion = str('{v}') ORDER BY verifiedat:u64 DESC", 20)

    def a_total(self, c, rng, flow):
        self.call(c, "total_count", flow, "count", "arkiv_getEntityCount", [], "")

    def a_range_proof(self, c, rng, flow):
        now = time.time()
        if self.height is None or now - self.height_at > 20:
            status, raw = c.post("/", {"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []})
            self.height, self.height_at = int(json.loads(raw)["result"], 16), now
        x = self.contract(rng)
        lo = int(x["matchid"], 16)
        body = {"height": str(self.height), "namespace": "1", "attribute": "matchid", "valueType": "u64",
                "lower": {"value": str(lo), "inclusive": True}, "upper": {"value": str(lo + 20), "inclusive": False}}
        self.call(c, "range_proof", flow, "proof", "/signed/v1/query/range", body, f"matchid [{lo}, {lo + 20})")

    ACTIONS = {
        "contract_by_address": (a_contract_by_address, 22),
        "contract_flow": (a_contract_flow, 14),
        "by_hash": (a_by_hash, 14),
        "get_entity": (a_get_entity, 14),
        "contracts_same_code": (a_same_code, 4),
        "by_deployer": (a_by_deployer, 6),
        "by_name": (a_by_name, 5),
        "count_term": (a_count_term, 4),
        "count_and": (a_count_and, 3),
        "range_matchid": (a_range_matchid, 4),
        "range_blocknumber": (a_range_block, 3),
        "range_verifiedat": (a_range_verifiedat, 2),
        "page_walk": (a_page_walk, 2),
        "order_by": (a_order_by, 1),
        "total_count": (a_total, 1),
        "range_proof": (a_range_proof, 0),  # the full node takes a canonical request; not in the mix
    }

    # ---- running ---------------------------------------------------------
    def worker(self, number, names, weights):
        rng = random.Random(self.args.seed * 1000 + number)
        client = Client(self.args.url)
        while time.time() < self.stop_at:
            if self.args.rate > 0:
                if not self.tokens.acquire(timeout=1):
                    continue
            name = rng.choices(names, weights)[0]
            try:
                self.ACTIONS[name][0](self, client, rng, next(self.flow))
            except Exception as error:  # noqa: BLE001 - keep the worker alive
                with self.log_lock:
                    self.log.write(json.dumps({"t": time.time(), "phase": self.args.phase, "class": name,
                                               "err": f"action: {type(error).__name__}: {error}"[:200]}) + "\n")

    def run(self):
        mix = {name: weight for name, (_, weight) in self.ACTIONS.items()}
        if self.args.mix:
            mix = {}
            for item in self.args.mix.split(","):
                name, _, weight = item.partition("=")
                assert name in self.ACTIONS, name
                mix[name] = float(weight or 1)
        names, weights = list(mix), list(mix.values())
        threads = [threading.Thread(target=self.worker, args=(n, names, weights), daemon=True)
                   for n in range(self.args.concurrency)]
        for thread in threads:
            thread.start()
        started = time.time()
        released = 0
        while time.time() < self.stop_at:
            time.sleep(0.02)
            if self.args.rate > 0:
                due = int((time.time() - started) * self.args.rate) - released
                for _ in range(min(due, self.args.concurrency * 4)):
                    self.tokens.release()
                released += max(due, 0)
        for thread in threads:
            thread.join(timeout=130)
        self.log.flush()
        total = sum(self.counts.values())
        print(json.dumps({"phase": self.args.phase, "seconds": round(time.time() - started),
                          "calls": total, "perSecond": round(total / max(time.time() - started, 1), 1),
                          "byClass": dict(sorted(self.counts.items()))}))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--url", required=True)
    p.add_argument("--params", required=True)
    p.add_argument("--log", required=True)
    p.add_argument("--phase", required=True)
    p.add_argument("--duration", type=float, required=True)
    p.add_argument("--concurrency", type=int, default=4)
    p.add_argument("--rate", type=float, default=0, help="user actions per second in all; 0 = as fast as possible")
    p.add_argument("--popularity", choices=["zipf", "uniform"], default="zipf")
    p.add_argument("--mix", default="")
    p.add_argument("--seed", type=int, default=1)
    Load(p.parse_args()).run()


if __name__ == "__main__":
    main()
