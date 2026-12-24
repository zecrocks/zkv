//! Off-chain batches end to end: a file of signed writes behind one on-chain
//! `BATCH` memo, read by clients that have to download it.
//!
//! The Arweave gateway is a stand-in on localhost (`ZKV_ARWEAVE_GATEWAYS`), so
//! the test decides which files can be fetched and when. What it proves that the
//! offline tests can't: the file is really fetched as part of a sync, a reader
//! that cannot get it stops at the batch and says so, both recover (when the
//! file turns up, or when an owner voids the batch), and every reader then
//! agrees, including after the blocks are deep enough for the snapshot.
//!
//! Skips cleanly unless `ZEBRAD_BIN`, `LIGHTWALLETD_BIN` and `ZKV_FUNDER_BIN` are
//! all set (see README.md).

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use zkv_regtest_harness::{resolve_bin, wait_until, FundedStack, Zebrad, Zkv};

const FUND_ZATOSHIS: u64 = 10_000_000;
const CONFIRM_BLOCKS: u32 = 5;
const DB: &str = "db";
const READER: &str = "reader";

/// An Arweave gateway that serves the files it was given, and says that each was
/// mined in block 1 of an Arweave whose tip is `tip`.
#[derive(Clone, Default)]
struct Gateway {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    tip: Arc<AtomicU64>,
}

impl Gateway {
    /// Serve on a thread of its own: the test blocks on `zkv` subprocesses.
    fn start(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the gateway");
        let url = format!("http://{}", listener.local_addr().expect("gateway address"));
        let Gateway { files, tip } = self.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let mut request = String::from_utf8_lossy(&buf[..n]).into_owned();
                // A query's JSON body can arrive after its headers.
                while request.starts_with("POST") && !request.ends_with('}') {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => request.push_str(&String::from_utf8_lossy(&buf[..n])),
                        _ => break,
                    }
                }
                let path = request.split(' ').nth(1).unwrap_or("");
                let id = path.strip_prefix("/raw/").unwrap_or("");
                let file = if path == "/graphql" {
                    let tip = tip.load(Ordering::Relaxed);
                    let blocks = format!(r#"{{"edges":[{{"node":{{"height":{tip}}}}}]}}"#);
                    let answer = format!(
                        r#"{{"data":{{"transaction":{{"block":{{"height":1}}}},"blocks":{blocks}}}}}"#
                    );
                    Some(answer.into_bytes())
                } else {
                    files.lock().unwrap().get(id).cloned()
                };
                let (status, body) = match file {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", Vec::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        url
    }

    fn upload(&self, id: &str, file: &Path) {
        let bytes = std::fs::read(file).expect("read the batch file");
        self.files.lock().unwrap().insert(id.to_owned(), bytes);
    }

    fn lose(&self, id: &str) {
        self.files.lock().unwrap().remove(id);
    }
}

#[tokio::test]
async fn regtest_batch_lifecycle() {
    let (Some(zebrad_bin), Some(lwd_bin), Some(funder_bin)) = (
        resolve_bin("ZEBRAD_BIN"),
        resolve_bin("LIGHTWALLETD_BIN"),
        resolve_bin("ZKV_FUNDER_BIN"),
    ) else {
        eprintln!("SKIP regtest_batch_lifecycle: the funded stack is not configured");
        return;
    };
    let gateway = Gateway::default();
    std::env::set_var("ZKV_ARWEAVE_GATEWAYS", gateway.start());

    let stack = FundedStack::up(&zebrad_bin, &lwd_bin, &funder_bin)
        .await
        .expect("bring up a funded regtest stack");
    let zebrad = &stack.zebrad;
    let zkv = Zkv::new(stack.lwd.grpc_port).expect("set up zkv home");
    let (address, funding_ua) = zkv.create_db(DB).expect("create the database");
    stack
        .fund(&funding_ua, FUND_ZATOSHIS)
        .await
        .expect("fund the database");
    zkv.init_until_confirmed(DB, zebrad, Duration::from_secs(300))
        .await
        .expect("broadcast + confirm INIT");
    mine(zebrad).await;
    zkv.set(DB, "greeting", "hello")
        .expect("a write of its own");
    mine(zebrad).await;
    wait_for_value(&zkv, DB, "greeting", Some("hello")).await;

    // ---- Build, and the two refusals before anything is spent ----------------
    let dir = tempfile::tempdir().expect("scratch dir");
    let build = |name: &str, lines: &str| {
        let (input, out) = (
            dir.path().join(name),
            dir.path().join(format!("{name}.zkv")),
        );
        std::fs::write(&input, lines).expect("write the batch input");
        let args = ["admin", "batch", "build"];
        let paths = [input.to_str().unwrap(), "--out", out.to_str().unwrap()];
        zkv.ok_online(Some(DB), &[&args[..], &paths[..]].concat())
            .expect("batch build");
        out
    };
    let first = build(
        "first",
        concat!(
            "{\"set\":\"greeting\",\"value\":\"from a file\",\"comment\":\"why\"}\n",
            "{\"set\":\"multi\",\"value\":\"a\\nb\"}\n",
            "{\"set\":\"counter\",\"value\":\"1\"}\n",
            "{\"set\":\"counter\",\"value\":\"2\"}\n",
            "{\"set\":\"temp\",\"value\":\"x\"}\n",
            "{\"del\":\"temp\"}\n",
        ),
    );
    let first_id = "A".repeat(43);
    let anchor = |file: &Path, id: &str| {
        zkv.run_online(
            Some(DB),
            &["admin", "batch", "anchor", file.to_str().unwrap(), id],
        )
        .expect("spawn batch anchor")
    };
    let early = anchor(&first, &first_id);
    assert!(
        !early.status_ok && early.stderr.contains("cannot be read back"),
        "a file nobody can fetch must not be anchored:\n{}",
        early.stderr
    );
    gateway.upload(&first_id, &first);
    gateway.tip.store(9, Ordering::Relaxed);
    let fresh = anchor(&first, &first_id);
    assert!(
        !fresh.status_ok && fresh.stderr.contains("9 of 10 confirmations"),
        "a file Arweave could still drop must not be anchored:\n{}",
        fresh.stderr
    );
    gateway.tip.store(10, Ordering::Relaxed);
    let closed = anchor(&first, &first_id);
    assert!(
        !closed.status_ok && closed.stderr.contains("offchain on"),
        "batches are off by default:\n{}",
        closed.stderr
    );

    zkv.ok_online(Some(DB), &["admin", "config", "offchain", "on"])
        .expect("turn batches on");
    mine(zebrad).await;
    // On a machine of its own, so it cannot share the owner's copy of a file.
    let reader = Zkv::new(stack.lwd.grpc_port).expect("set up the reader's home");
    reader.watch(&address, READER).expect("watch the database");

    // ---- Anchor it, and write on top before it is mined ----------------------
    let anchored = anchor(&first, &first_id);
    assert!(anchored.status_ok, "{}", anchored.stderr);
    let first_txid = anchored.stdout.trim().to_owned();
    zkv.set(DB, "counter", "3")
        .expect("a write right after the anchor");
    gateway.lose(&first_id);
    mine(zebrad).await;
    // The write takes the sequence after the file's two, so it counts whichever
    // of the two transactions comes first in the block.
    wait_for_value(&zkv, DB, "counter", Some("3")).await;
    wait_for_value(&zkv, DB, "greeting", Some("from a file")).await;
    wait_for_value(&zkv, DB, "multi", Some("a\nb")).await;
    wait_for_value(&zkv, DB, "temp", None).await;

    // ---- A reader without the file stops at the batch, and says so -----------
    wait_until(
        || {
            let out = reader.run_online(Some(READER), &["get", "greeting", "-c", "1"])?;
            Ok(out.stdout.trim() == "hello" && out.stderr.contains("could not be fetched"))
        },
        "the reader to stop at the batch",
        Duration::from_secs(90),
    )
    .await
    .expect("a reader without the file");
    assert_eq!(
        reader.get(READER, "multi", 1).expect("get multi"),
        None,
        "nothing from the batch may show"
    );
    gateway.upload(&first_id, &first);
    wait_for_value(&reader, READER, "greeting", Some("from a file")).await;
    wait_for_value(&reader, READER, "counter", Some("3")).await;

    let history = reader.history_json(READER, 1).expect("history");
    assert_eq!(history, zkv.history_json(DB, 1).expect("history"));
    let from_file: Vec<_> = history["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter(|e| e["txid"] == first_txid.as_str())
        .collect();
    assert_eq!(from_file.len(), 6, "{history}");
    let oldest = from_file.last().unwrap();
    assert_eq!(oldest["key"], "greeting", "{oldest}");
    assert_eq!(oldest["batch"]["index"], 1, "{oldest}");
    assert_eq!(oldest["comment"], "why", "{oldest}");
    assert_eq!(oldest["verified"], true, "{oldest}");

    // ---- A lost file, and the way out ----------------------------------------
    let second = build("second", "{\"set\":\"lost\",\"value\":\"1\"}\n");
    let second_id = "B".repeat(43);
    gateway.upload(&second_id, &second);
    let anchored = anchor(&second, &second_id);
    assert!(anchored.status_ok, "{}", anchored.stderr);
    let second_txid = anchored.stdout.trim().to_owned();
    mine(zebrad).await;
    wait_for_value(&zkv, DB, "lost", Some("1")).await;
    zkv.set(DB, "later", "1").expect("a write after the batch");
    // A second owner, added only after the batch. It has no funds of its own.
    let (co_owner, _) = zkv.create_db("co").expect("create the second owner");
    let co_key = zkv.inspect_json(&co_owner).expect("inspect")["signing_key"]
        .as_str()
        .expect("signing_key")
        .to_owned();
    zkv.ok_online(Some(DB), &["roles", "owner", "add", &co_key])
        .expect("add the second owner");
    mine(zebrad).await;
    wait_for_value(&zkv, DB, "later", Some("1")).await;

    gateway.lose(&second_id);
    std::fs::remove_dir_all(zkv.db_dir(DB).join("blobs")).expect("drop the owner's own copy");
    let stuck = zkv
        .run_online(Some(DB), &["set", "x", "1"])
        .expect("spawn a write while halted");
    assert!(
        !stuck.status_ok && stuck.stderr.contains("batch void"),
        "a write on top of unknown state must be refused:\n{}",
        stuck.stderr
    );
    let output_index = {
        let warning = stuck.stderr.split(&format!("{second_txid}:")).nth(1);
        let rest = warning.expect("the refusal names the anchor");
        rest.split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .to_owned()
    };
    // This reader has replayed nothing since the batch, and still has to know
    // that the second owner is one: only the fee stops them.
    let void_as_co = [
        "admin",
        "batch",
        "void",
        &second_txid,
        &output_index,
        "--yes",
        "--as",
        "co",
    ];
    let broke = zkv
        .run_online(Some(DB), &void_as_co)
        .expect("spawn a void by the second owner");
    assert!(
        !broke.status_ok
            && broke.stderr.contains("insufficient balance")
            && !broke.stderr.contains("not an owner"),
        "a later owner may void a batch, if they can pay:\n{}",
        broke.stderr
    );
    zkv.ok_online(
        Some(DB),
        &[
            "admin",
            "batch",
            "void",
            &second_txid,
            &output_index,
            "--yes",
        ],
    )
    .expect("void the lost batch");
    mine(zebrad).await;
    for (zkv, db) in [(&zkv, DB), (&reader, READER)] {
        wait_for_value(zkv, db, "later", Some("1")).await;
        wait_for_value(zkv, db, "lost", None).await;
    }

    // ---- The same answers once the snapshot has taken it all in ---------------
    let keys = zkv.keys(DB, "*", 1).expect("keys");
    let writes = |zkv: &Zkv, db: &str| -> Vec<(String, String)> {
        let history = zkv.history_json(db, 1).expect("history");
        let entries = history["entries"].as_array().expect("entries").iter();
        // The snapshot keeps only the writes that counted.
        entries
            .filter(|e| e["verified"] == true)
            .map(|e| (e["key"].to_string(), e["value"].to_string()))
            .collect()
    };
    let before = writes(&zkv, DB);
    zebrad.generate_blocks(110).await.expect("bury the batches");
    let tip = zebrad.tip_height().await.expect("tip");
    for (zkv, db) in [(&zkv, DB), (&reader, READER)] {
        wait_until(
            || {
                let out = zkv.run_online(Some(db), &["sync"])?;
                Ok(out.stdout.trim() == tip.to_string() || out.stderr.contains(&tip.to_string()))
            },
            "the wallet to reach the tip",
            Duration::from_secs(90),
        )
        .await
        .expect("sync past the snapshot depth");
        assert_eq!(zkv.keys(db, "*", 1).expect("keys"), keys, "{db}");
        assert_eq!(writes(zkv, db), before, "{db}");
        assert_eq!(
            zkv.get(db, "counter", 1).expect("get").as_deref(),
            Some("3"),
            "{db}"
        );
    }
}

async fn mine(zebrad: &Zebrad) {
    zebrad.generate_blocks(CONFIRM_BLOCKS).await.expect("mine");
}

async fn wait_for_value(zkv: &Zkv, db: &str, key: &str, expected: Option<&str>) {
    wait_until(
        || Ok(zkv.get(db, key, 1)?.as_deref() == expected),
        &format!("{db}: {key} == {expected:?}"),
        Duration::from_secs(90),
    )
    .await
    .expect("the expected value");
}
