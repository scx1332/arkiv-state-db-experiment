#!/usr/bin/env python3
"""Upgrade check between two arkiv-proposer builds whose run directories are
not compatible; local and isolated.

OLD_BIN (required) and NEW_BIN (default target/debug/arkiv-proposer) name the
two binaries: OLD is 0.2.0-alpha.2 or earlier (history in `history.redb`,
state in store format 1 or 2), NEW keeps the history in `history/`
(docs/proposals/2026-12-08-append-only-history.md) and the state in store
format 3 (docs/proposals/2026-12-08-state-store-write-order.md). Run
directories and snapshots do not move between them; blocks and headers do
(the state root is the same). The script never touches a retained
deployment:

1. OLD produces a chain with a state window past the record floor. A NEW full
   follower and a NEW light client follow it (NEW accepts OLD's blocks).
2. NEW refuses OLD's run directories (producer, full, light) with a message
   that names the file and asks for an empty run directory, and changes
   nothing in them; given OLD's state file alone, it refuses it naming the
   store format and saying to start from genesis.
3. NEW refuses a snapshot OLD makes of its full follower, naming the store
   format, and leaves the run directory empty.
4. NEW produces a chain. An OLD full follower and an OLD light client follow
   it from genesis (OLD accepts NEW's blocks); answers agree on every full
   node.
5. OLD refuses NEW's run directories (producer, full, light) and changes
   nothing in them.
6. OLD refuses a snapshot NEW makes, and leaves the run directory empty.
"""
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
OLD = Path(os.environ["OLD_BIN"])
NEW = Path(os.environ.get("NEW_BIN", ROOT / "target/debug/arkiv-proposer"))
PERIOD_MS = 100
# Records expire once a height is 256 blocks old (the request identity window).
PAST_FLOOR = 300


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def rest(base, path, body=None, token=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    req = urllib.request.Request(base + "/signed/v1/" + path,
                                 data=None if body is None else json.dumps(body).encode(), headers=headers)
    with urllib.request.urlopen(req, timeout=10) as response:
        return json.load(response)


def rpc(base, method, params):
    body = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    req = urllib.request.Request(base + "/", data=json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            return json.load(response)
    except urllib.error.HTTPError as error:
        return json.load(error)


def wait(what, callback, limit=120):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        try:
            value = callback()
            if value:
                return value
        except (OSError, urllib.error.URLError, KeyError, ValueError):
            pass
        time.sleep(0.1)
    raise AssertionError("timed out waiting for " + what)


def height(base):
    return int(rest(base, "status")["head"]["height"])


def fingerprint(directory):
    """Every file under `directory` and the SHA-256 of its bytes."""
    return {str(path.relative_to(directory)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(directory.rglob("*")) if path.is_file()}


def main():
    processes = {}
    names = ("old-producer", "old-private", "new-full", "new-light", "new-snap",
             "new-producer", "new-private", "old-full", "old-light", "old-snap")
    with tempfile.TemporaryDirectory(prefix="arkiv-upgrade-smoke-", dir=os.environ.get("TMPDIR")) as temporary:
        directory = Path(temporary)
        token = secrets.token_hex(32)
        environment = dict(os.environ, ARKIV_PROPOSER_TOKEN=token)
        url = {name: f"http://127.0.0.1:{port()}" for name in names}

        def cli(binary, *args, check=True):
            result = subprocess.run([str(binary), *map(str, args)], env=environment, text=True,
                                    capture_output=True, timeout=300)
            if check:
                assert result.returncode == 0, (args, result.stderr[-2000:])
                return result.stdout.strip()
            return result

        def start(name, binary, arguments, ready=True):
            log = (directory / (name + ".log")).open("a")
            log.write(f"=== {binary} {' '.join(arguments)}\n")
            log.flush()
            processes[name] = subprocess.Popen([str(binary), *arguments], env=environment, stdout=log, stderr=log)
            log.close()
            if ready:
                wait(name + " status", lambda: rest(url[name], "status"))

        def stop(name):
            process = processes.pop(name)
            process.terminate()
            assert process.wait(timeout=30) == 0, name + " did not stop cleanly"

        def refused(binary, name, arguments, *expected, opens=()):
            """`binary` exits on the run directory of node `name` without
            serving and without changing a file in it, except the redb files
            `opens` it opens and closes (redb rewrites a file's header when
            it closes it)."""
            run_dir = directory / name
            before = fingerprint(run_dir)
            log = directory / (name + "-refused.log")
            with log.open("w") as out:
                process = subprocess.Popen([str(binary), *arguments], env=environment, stdout=out, stderr=out)
                try:
                    code = process.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise AssertionError(f"{binary.name} started on {name}'s run directory")
            text = log.read_text()
            assert code != 0, (name, text[-2000:])
            for part in expected:
                assert part in text, (name, part, text[-2000:])
            after = fingerprint(run_dir)
            changed = sorted(file for file in set(before) | set(after) if before.get(file) != after.get(file))
            assert set(changed) <= set(opens), (name, "changed", changed)
            return " / ".join(text.strip().splitlines()[-2:])

        def transaction(binary, producer, key, nonce, request):
            (directory / "payload").write_bytes(b"upgrade-smoke-payload-%d" % nonce)
            out = directory / f"{producer}-{key}-{nonce}.tx"
            cli(binary, "create", "--key-file", directory / (key + ".key"), "--genesis-file",
                directory / producer / "genesis.bin", "--nonce", nonce, "--request-id", "0x" + request * 32,
                "--data-file", directory / "payload", "--out", out, "--salt", nonce)
            body = {"transactionBytes": "0x" + out.read_bytes().hex()}
            rest(url[producer], "transactions", body)
            tx = wait("inclusion", lambda: (s := rest(url[producer], "transactions", body))["status"] == "included" and s)
            return int(tx["height"])

        def producer_args(name, private):
            return list(map(str, [
                "producer", "--run-dir", directory / name, "--key-file", directory / "producer.key",
                "--listen", url[name][7:], "--private-listen", url[private][7:],
                "--allocations-file", directory / "allocations.json", "--block-period-ms", PERIOD_MS,
                "--start", "running", "--state-retention", "8"]))

        def pins_of(producer):
            status = rest(url[producer], "status")
            identity = status["identity"]
            return ["--genesis-hash", identity["genesisHash"], "--proposer", status["proposer"],
                    "--chain-id", identity["chainId"], "--source-id", identity["sourceId"], "--run-id", identity["runId"]]

        def full_args(name, producer, private, pins):
            return ["full", "--run-dir", str(directory / name), "--listen", url[name][7:],
                    "--replication-peer", url[private], "--state-retention", "8", "--peer", url[producer], *pins]

        def light_args(name, producer, pins):
            return ["light", "--run-dir", str(directory / name), "--listen", url[name][7:], "--peer", url[producer], *pins]

        def snapshot_refused(maker, follower, installer, name, producer, pins, *expected):
            """`maker` snapshots the stopped `follower`; `installer` refuses
            to install it as `name` and leaves no file there."""
            out = directory / (follower + "-snapshot")
            created = json.loads(cli(maker, "snapshot", "create", "--run-dir", directory / follower, "--out", out))
            assert sorted(p.name for p in out.iterdir()) == [
                "certificate.bin", "genesis.bin", "history.redb", "node.redb", "snapshot.json"], created
            result = cli(installer, "snapshot", "install", "--from", out, *pins,
                         "--run-dir", directory / name, "--peer", url[producer], check=False)
            text = result.stdout + result.stderr
            assert result.returncode != 0, ("installed", text[-2000:])
            for part in expected:
                assert part in text, (part, text[-2000:])
            run_dir = directory / name
            assert not run_dir.exists() or not any(p.is_file() for p in run_dir.rglob("*")), \
                sorted(map(str, run_dir.rglob("*")))
            return " / ".join(text.strip().splitlines()[-2:])

        try:
            addresses = {name: cli(NEW, "keygen", "--out", directory / (name + ".key")) for name in ("producer", "alice")}
            (directory / "allocations.json").write_text(json.dumps({a: str(1000 * 10**18) for a in addresses.values()}))

            # 1. OLD produces; NEW follows.
            start("old-producer", OLD, producer_args("old-producer", "old-private"))
            old_pins = pins_of("old-producer")
            start("new-full", NEW, full_args("new-full", "old-producer", "old-private", old_pins))
            start("new-light", NEW, light_args("new-light", "old-producer", old_pins))
            start("old-full", OLD, full_args("old-full", "old-producer", "old-private", old_pins))
            start("old-light", OLD, light_args("old-light", "old-producer", old_pins))
            early = [transaction(OLD, "old-producer", "alice", nonce, "%02x" % (0x10 + nonce)) for nonce in range(3)]
            wait("the record floor to pass the early blocks",
                 lambda: height(url["old-producer"]) > early[-1] + PAST_FLOOR, 180)
            assert int(rest(url["old-producer"], "status")["recordFloor"]) > early[-1]
            rest(url["old-private"], "control", {"action": "pause"}, token)
            target = height(url["old-producer"])
            for name in ("new-full", "new-light", "old-full", "old-light"):
                wait(name + " to follow OLD", lambda name=name: height(url[name]) >= target, 300)
            pinned = hex(target)
            head = rpc(url["old-producer"], "eth_getBlockByNumber", [pinned, False])["result"]
            assert rpc(url["new-full"], "eth_getBlockByNumber", [pinned, False])["result"] == head
            assert rest(url["new-light"], "status")["head"] == rest(url["old-producer"], "status")["head"]
            # Below the record floor the kept bodies answer, on NEW as on OLD.
            for block in early:
                served = rpc(url["new-full"], "eth_getTransactionByBlockNumberAndIndex", [hex(block), "0x0"])
                assert served["result"]["blockNumber"] == hex(block), served
            rest(url["old-private"], "control", {"action": "resume"}, token)
            for name in ("old-full", "old-light", "new-full", "new-light"):
                stop(name)
            stop("old-producer")

            # 2. NEW refuses OLD's run directories, naming the file.
            refusals = {}
            for name, file, arguments in [
                ("old-producer", "history.redb", producer_args("old-producer", "old-private")),
                ("old-full", "history.redb", full_args("old-full", "old-producer", "old-private", old_pins)),
                ("old-light", "headers.redb", light_args("old-light", "old-producer", old_pins)),
            ]:
                refusals[name] = refused(NEW, name, arguments, file, "empty run directory")
            # OLD's state file alone (as if its history had been moved
            # away): refused by its store format, with what to do.
            alone = directory / "old-state-alone"
            alone.mkdir()
            (alone / "node.redb").write_bytes((directory / "old-full" / "node.redb").read_bytes())
            alone_args = producer_args("old-producer", "old-private")
            alone_args[alone_args.index("--run-dir") + 1] = str(alone)
            refusals["old-state-alone"] = refused(
                NEW, "old-state-alone", alone_args, "store format", "from genesis", opens=("node.redb",))

            # 3. NEW refuses OLD's snapshot (its peer check passes first).
            start("old-producer", OLD, producer_args("old-producer", "old-private"))
            refusals["old-snapshot"] = snapshot_refused(
                OLD, "old-full", NEW, "new-snap", "old-producer", old_pins, "store format")
            stop("old-producer")

            # 4. NEW produces; OLD follows from genesis.
            start("new-producer", NEW, producer_args("new-producer", "new-private"))
            new_pins = pins_of("new-producer")
            # The followers of OLD's chain step aside for those of NEW's.
            for name in ("new-full", "new-light", "old-full", "old-light"):
                os.rename(directory / name, directory / (name + "-of-old"))
            start("new-full", NEW, full_args("new-full", "new-producer", "new-private", new_pins))
            start("new-light", NEW, light_args("new-light", "new-producer", new_pins))
            start("old-full", OLD, full_args("old-full", "new-producer", "new-private", new_pins))
            start("old-light", OLD, light_args("old-light", "new-producer", new_pins))
            late = [transaction(NEW, "new-producer", "alice", nonce, "%02x" % (0x20 + nonce)) for nonce in range(4)]
            rest(url["new-private"], "control", {"action": "pause"}, token)
            target = height(url["new-producer"])
            assert target >= late[-1]
            for name in ("old-full", "old-light", "new-full", "new-light"):
                wait(name + " to follow NEW", lambda name=name: height(url[name]) >= target, 300)
            pinned = hex(target)
            head = rpc(url["new-producer"], "eth_getBlockByNumber", [pinned, False])["result"]
            for name in ("old-full", "new-full"):
                assert rpc(url[name], "eth_getBlockByNumber", [pinned, False])["result"] == head, name
            for name in ("old-light", "new-light"):
                assert rest(url[name], "status")["head"] == rest(url["new-producer"], "status")["head"], name
            query = ["group = u64(1)", {"atBlock": pinned, "select": {"key": True, "count": True}}]
            answers = {name: rpc(url[name], "arkiv_query", query)["result"]
                       for name in ("new-producer", "old-full", "new-full")}
            assert answers["new-producer"]["count"] == "0x4", answers
            for answer in answers.values():
                answer.pop("cursor", None)
            assert answers["old-full"] == answers["new-producer"] == answers["new-full"], answers
            rest(url["new-private"], "control", {"action": "resume"}, token)
            for name in ("old-full", "old-light", "new-full", "new-light"):
                stop(name)
            stop("new-producer")

            # 5. OLD refuses NEW's run directories without changing them.
            # OLD opens node.redb (and closes it again) before it reaches the
            # history; the history and the text file stay as they are.
            for name, arguments, opens in [
                ("new-producer", producer_args("new-producer", "new-private"), ("node.redb",)),
                ("new-full", full_args("new-full", "new-producer", "new-private", new_pins), ("node.redb",)),
                ("new-light", light_args("new-light", "new-producer", new_pins), ()),
            ]:
                refusals[name] = refused(OLD, name, arguments, opens=opens)
            for name, file in (("new-producer", "history.redb"), ("new-full", "history.redb"),
                               ("new-light", "headers.redb")):
                assert (directory / name / file).read_bytes().startswith(b"arkiv: "), name

            # 6. OLD refuses NEW's snapshot.
            start("new-producer", NEW, producer_args("new-producer", "new-private"))
            refusals["new-snapshot"] = snapshot_refused(
                NEW, "new-full", OLD, "old-snap", "new-producer", new_pins)
            stop("new-producer")

            versions = [cli(binary, "--version").split()[-1] for binary in (OLD, NEW)]
            print(f"PASS: {versions[0]} <-> {versions[1]}: followers both ways (full and light), "
                  f"run directories and snapshots refused both ways")
            for name, line in refusals.items():
                print(f"  {name}: {line[:200]}")
        except Exception:
            for log in sorted(directory.glob("*.log")):
                print(f"--- {log.name}\n" + log.read_text()[-4000:])
            raise
        finally:
            for process in processes.values():
                process.kill()


if __name__ == "__main__":
    main()
