//! `--read-trace` in `arkiv-proposer`: a producer of a prefilled chain,
//! restarted with the flag so its caches are cold, writes one well-formed
//! line per detached read, naming the maps, store reads and file reads each
//! one made; other requests write none, and the flags are refused where
//! they do not apply.

mod cli_support;
mod signed_support;

use alloy_primitives::U256;
use arkiv_db::{Cell, CellName, Value, encode};
use arkiv_node::{
    accounts::AccountConfig,
    genesis_bundle::PrefillEntity,
    signed::protocol::{SignedGenesis, SignedLimits, default_native_genesis},
};
use cli_support::{Child, Temp, free_port, http, ready, refused};
use serde_json::{Value as Json, json};
use signed_support::signer;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_arkiv-proposer");
const ENTITIES: u64 = 24;

/// A streaming genesis bundle with [`ENTITIES`] prefilled entities, each
/// with an indexed `n` (its number) and an unindexed `body`, and the
/// proposer's key file.
fn bundle(dir: &Path) -> (PathBuf, PathBuf) {
    let proposer = signer(1).address();
    let base = SignedGenesis {
        genesis: default_native_genesis(9453, 1000, 1000),
        run_id: [0x5b; 16],
        proposer: *proposer.as_bytes(),
        block_period_ms: 1000,
        limits: SignedLimits::default(),
        accounts: AccountConfig::new(vec![(proposer, U256::from(10).pow(U256::from(30)))]).unwrap(),
        prefill: None,
    };
    let rows: Vec<PrefillEntity> = (0..ENTITIES)
        .map(|n| PrefillEntity {
            creator: [2; 20],
            create_nonce: n,
            salt: n as u128,
            expires_at_height: 100_000 + n,
            flags: 0,
            attributes: vec![
                (
                    CellName::new("body").unwrap(),
                    Cell::field(Value::bytes(format!("entity {n}").as_bytes())),
                ),
                (CellName::new("n").unwrap(), Cell::attribute(Value::U64(n))),
            ],
        })
        .collect();
    let (base_path, stream, key, out) = (
        dir.join("base.bin"),
        dir.join("input.bin"),
        dir.join("proposer.key"),
        dir.join("bundle"),
    );
    std::fs::write(&base_path, encode(&base)).unwrap();
    std::fs::write(
        &stream,
        arkiv_node::genesis_streaming::write_stream(rows.iter()),
    )
    .unwrap();
    std::fs::write(&key, format!("0x{}", "01".repeat(32))).unwrap();
    let built = Command::new(BIN)
        .args(["genesis", "stream-build"])
        .arg(&base_path)
        .arg("--prefill")
        .arg(&stream)
        .arg("--out")
        .arg(&out)
        .args(["--sponsor", &arkiv_node::text::hex(proposer.as_bytes())])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    (out, key)
}

/// A paused producer of the bundle on `port`, logging to `log`.
fn start(args: &[String], log: &Path, port: u16) -> Child {
    let mut child = Child(
        Command::new(BIN)
            .args(args)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(log).unwrap())
            .spawn()
            .unwrap(),
    );
    ready(&mut child, port, "/signed/v1/status", log).unwrap();
    child
}

/// SIGTERM, and a clean exit.
fn stop(mut child: Child, log: &Path) {
    let pid = child.0.id().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the node keeps running");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "{}",
        std::fs::read_to_string(log).unwrap_or_default()
    );
}

fn rpc(port: u16, method: &str, params: Json) -> Json {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    http(port, "POST", "/", Some(&body.to_string()), None).unwrap()
}

/// The trace file's lines, each parsed.
fn lines(path: &Path) -> Vec<Json> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

/// Checks the members every line has and the consistency of its lists
/// with its totals, given the list cap.
fn check_shape(line: &Json, cap: u64) {
    for member in [
        "t",
        "label",
        "request",
        "ok",
        "error",
        "ms",
        "queueMs",
        "lockMs",
        "cpuMs",
        "height",
        "result",
        "units",
        "sort",
        "maps",
        "store",
        "backend",
        "files",
        "events",
        "io",
        "eventsDropped",
        "ioDropped",
    ] {
        assert!(line.get(member).is_some(), "{member} missing: {line}");
    }
    assert!(line["ms"].as_f64().unwrap() >= 0.0);
    assert!(line["cpuMs"].as_f64().unwrap() >= 0.0);
    let events = line["events"].as_array().unwrap();
    for event in events {
        let [map, kind, id, bytes, reads, us] = &event.as_array().unwrap()[..] else {
            panic!("event shape: {event}")
        };
        assert!(line["maps"].get(map.as_str().unwrap()).is_some(), "{event}");
        assert!(
            ["branch", "extension", "bucket", "value", "raw"].contains(&kind.as_str().unwrap())
        );
        assert_eq!(id.as_str().unwrap().len(), 16);
        assert!(bytes.as_u64().unwrap() > 0);
        assert!(reads.is_u64() && us.is_u64());
    }
    // Every object read is an event or a dropped one.
    let loads: u64 = line["maps"]
        .as_object()
        .unwrap()
        .values()
        .map(|map| {
            ["nodeMisses", "valueMisses", "rawReads"]
                .iter()
                .map(|field| map[*field].as_u64().unwrap())
                .sum::<u64>()
        })
        .sum();
    let dropped = line["eventsDropped"].as_u64().unwrap();
    assert_eq!(events.len() as u64 + dropped, loads, "{line}");
    assert!(events.len() as u64 <= cap);
    // Every backend read is listed or dropped, in a named file.
    let io = line["io"].as_array().unwrap();
    let reads = line["backend"]["reads"].as_u64().unwrap();
    assert_eq!(io.len() as u64 + line["ioDropped"].as_u64().unwrap(), reads);
    let files = line["files"].as_array().unwrap();
    for read in io {
        let [offset, length, file] = &read.as_array().unwrap()[..] else {
            panic!("io shape: {read}")
        };
        assert!(offset.is_u64() && length.as_u64().unwrap() > 0);
        assert!((file.as_u64().unwrap() as usize) < files.len());
    }
}

#[test]
fn detached_reads_write_one_line_each_with_what_they_read() {
    let tmp = Temp::new("arkiv-read-trace-cli");
    let dir = &tmp.0;
    let (bundle, key) = bundle(dir);
    let port = free_port();
    let path = |name: &str| dir.join(name).display().to_string();
    let mut args: Vec<String> = [
        "producer",
        "--run-dir",
        &path("run"),
        "--bundle",
        &bundle.display().to_string(),
        "--key-file",
        &key.display().to_string(),
        "--listen",
        &format!("127.0.0.1:{port}"),
    ]
    .map(String::from)
    .to_vec();
    // The first start installs the genesis, leaving its pages in redb's
    // cache; the second starts cold, so the first reads reach the file.
    let log = dir.join("install.log");
    stop(start(&args, &log, port), &log);
    let trace = dir.join("trace.jsonl");
    const CAP: u64 = 8;
    args.extend(["--read-trace", &path("trace.jsonl")].map(String::from));
    args.extend(["--read-trace-events", &CAP.to_string()].map(String::from));
    let log = dir.join("traced.log");
    let node = start(&args, &log, port);
    assert!(lines(&trace).is_empty(), "nothing read yet");

    let page = rpc(port, "arkiv_query", json!(["n = u64(3)", {"limit": 5}]));
    let entity = page["result"]["data"][0]["key"].clone();
    assert!(entity.is_string(), "{page}");
    let found = rpc(port, "arkiv_getEntity", json!([entity]));
    assert_eq!(found["result"]["key"], entity);
    let count = rpc(
        port,
        "arkiv_getEntityCount",
        json!([{"query": "n >= u64(0)"}]),
    );
    assert_eq!(count["result"], ENTITIES);
    let refused = rpc(port, "arkiv_query", json!(["n = = 3"]));
    assert_eq!(refused["error"]["code"], -32001);
    let sorted = rpc(
        port,
        "arkiv_query",
        json!(["n >= u64(0) ORDER BY n:u64 DESC", {"limit": 2}]),
    );
    assert_eq!(sorted["result"]["data"].as_array().unwrap().len(), 2);
    // Not a detached read: no line.
    assert!(rpc(port, "eth_blockNumber", json!([]))["result"].is_string());
    drop(node);

    let lines = lines(&trace);
    let labels: Vec<_> = lines.iter().map(|line| line["label"].clone()).collect();
    assert_eq!(
        labels,
        [
            "arkiv_query",
            "arkiv_getEntity",
            "arkiv_getEntityCount",
            "arkiv_query",
            "arkiv_query"
        ]
    );
    for line in &lines {
        check_shape(line, CAP);
    }
    let [query, get, counted, parse, sorted] = &lines[..] else {
        unreachable!()
    };

    // The first read after the start: its loads miss the node cache and its
    // object reads reach the store. (Whether they reach the file depends on
    // the pages redb read while the node opened, which hold this whole small
    // state; `arkiv-db-redb` tests the file reads with no page cache.)
    assert_eq!(query["ok"], true);
    assert_eq!(
        query["request"],
        json!({"query": "n = u64(3)", "queryLength": 10, "atBlock": null, "limit": 5,
               "offset": null, "cursor": false, "select": null})
    );
    assert_eq!(query["height"], 0);
    assert!(query["units"].as_u64().unwrap() > 0);
    assert_eq!(query["result"]["entities"], 1);
    assert_eq!(query["result"]["cursor"], false);
    assert!(query["result"]["bytes"].as_u64().unwrap() > 100);
    for map in ["terms", "rows"] {
        let loads = &query["maps"][map];
        assert!(loads["nodeMisses"].as_u64().unwrap() > 0, "{map}: {query}");
        assert!(
            loads["nodeMissBytes"].as_u64().unwrap() > 0,
            "{map}: {query}"
        );
    }
    assert!(
        query["store"]["objectReads"].as_u64().unwrap() > 0,
        "{query}"
    );
    assert!(
        query["store"]["objectBytes"].as_u64().unwrap() > 0,
        "{query}"
    );
    for line in &lines {
        let files = line["files"].as_array().unwrap();
        assert!(files.iter().all(|file| file == "node.redb"), "{line}");
        // Every object a read loads is in the snapshot it pinned, so its
        // read session answers them all from one redb read transaction.
        let reads = line["store"]["objectReads"].as_u64().unwrap();
        let transactions = line["store"]["objectTransactions"].as_u64().unwrap();
        assert_eq!(transactions, reads.min(1), "{line}");
    }

    assert_eq!(get["ok"], true);
    assert_eq!(get["request"], json!({"key": entity, "block": null}));
    assert_eq!(get["result"]["entities"], 1);
    assert_eq!(get["height"], 0);
    // A key lookup is the key map, then the row: the row was loaded by the
    // query before it and is cached now. No term is read.
    assert!(
        get["maps"]["rows"]["nodeHits"].as_u64().unwrap() > 0,
        "{get}"
    );
    let keys = &get["maps"]["keys"];
    let loads = keys["nodeHits"].as_u64().unwrap() + keys["nodeMisses"].as_u64().unwrap();
    assert!(loads > 0, "{get}");
    assert!(get["maps"]["terms"].is_null(), "{get}");
    // Each pinned the head, whose manifest the engine holds: no record read.
    for line in [query, get, counted] {
        assert_eq!(line["store"]["recordReads"], 0, "{line}");
    }

    assert_eq!(counted["ok"], true);
    assert_eq!(counted["result"]["count"], ENTITIES);
    assert!(counted["maps"]["terms"].is_object(), "{counted}");

    // Refused while parsing: nothing pinned, nothing read.
    assert_eq!(parse["ok"], "query:parse");
    assert!(parse["error"].is_string());
    assert_eq!(parse["height"], Json::Null);
    assert_eq!(parse["maps"], json!({}));
    assert_eq!(parse["store"]["objectReads"], 0);

    // Only an `ORDER BY` page says how it was sorted: this one from the
    // index of `n`, which every entity holds.
    for line in [query, get, counted, parse] {
        assert_eq!(line["sort"], Json::Null, "{line}");
    }
    assert_eq!(sorted["ok"], true);
    assert_eq!(sorted["sort"], "index", "{sorted}");
}

#[test]
fn read_trace_flags_are_checked() {
    let tmp = Temp::new("arkiv-read-trace-flags");
    let dir = &tmp.0;
    let (bundle, key) = bundle(dir);
    let producer = |extra: &[&str]| -> Vec<String> {
        [
            "producer",
            "--run-dir",
            &dir.join("run").display().to_string(),
            "--bundle",
            &bundle.display().to_string(),
            "--key-file",
            &key.display().to_string(),
            "--listen",
            &format!("127.0.0.1:{}", free_port()),
        ]
        .iter()
        .chain(extra)
        .map(|arg| arg.to_string())
        .collect()
    };
    let file = dir.join("trace.jsonl").display().to_string();
    for (extra, code) in [
        (vec!["--read-trace-events", "16"], "InvalidRequest"),
        (
            vec!["--read-trace", &file, "--read-trace-events", "262145"],
            "InvalidRequest",
        ),
        (
            vec!["--read-trace", &file, "--read-trace-events", "x"],
            "InvalidRequest",
        ),
        (
            vec![
                "--read-trace",
                &dir.join("missing/trace.jsonl").display().to_string(),
            ],
            "StorageUnavailable",
        ),
    ] {
        let stderr = refused(BIN, &producer(&extra), &[]);
        assert!(stderr.contains(code), "{extra:?}: {stderr}");
    }
    // A light node serves no detached reads.
    let light = [
        "light",
        "--run-dir",
        &dir.join("light").display().to_string(),
        "--read-trace",
        &file,
    ]
    .map(String::from);
    assert!(refused(BIN, &light, &[]).contains("InvalidRequest"));
    assert!(!dir.join("trace.jsonl").exists());
}
