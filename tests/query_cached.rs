//! The cached-query layer and its safety properties, against a peer that
//! records every request and replies to each in turn.
//!
//! `query_cached` is cache-aside over a `SELECT`: a `Cache::Get`, then on a
//! miss a `Sql::Query` and a `Cache::Set`. These checks prove the sequence,
//! that a hit skips the query, that a different scope uses a different key, and
//! that a cache entry which is not a result set is rejected rather than served
//! as empty rows.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use tricoredb::{params, Client, Options, QueryCacheOptions, Result};

const TAG_RESPONSE: u8 = 3;
const TAG_HELLO_OK: u8 = 8;
const TAG_AUTH_OK: u8 = 9;

fn write_frame(stream: &mut TcpStream, tag: u8, body: &str) -> std::io::Result<()> {
    let mut frame = vec![1u8, tag];
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body.as_bytes());
    stream.write_all(&frame)?;
    stream.flush()
}

fn read_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut header = [0u8; 6];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes([header[2], header[3], header[4], header[5]]) as usize;
    let mut body = vec![0u8; length];
    if length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok(body)
}

/// Run `call` against a peer that answers each request with the next `data` in
/// `replies`, and return every request envelope the peer saw.
fn run<T>(
    replies: Vec<Value>,
    call: impl FnOnce(&mut Client) -> Result<T>,
) -> (Vec<Value>, Result<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (sender, receiver) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = read_frame(&mut stream); // HELLO
        let _ = write_frame(
            &mut stream,
            TAG_HELLO_OK,
            r#"{"ok":true,"message":"ok","features":7}"#,
        );
        let _ = read_frame(&mut stream); // AUTH
        let _ = write_frame(
            &mut stream,
            TAG_AUTH_OK,
            r#"{"ok":true,"session_id":"s-1"}"#,
        );
        for data in replies {
            match read_frame(&mut stream) {
                Ok(request) => {
                    let _ = sender.send(request);
                    let reply = json!({"request_id": "r", "status": "ok", "data": data});
                    let _ = write_frame(&mut stream, TAG_RESPONSE, &reply.to_string());
                }
                Err(_) => break,
            }
        }
        let _ = read_frame(&mut stream); // CLOSE
    });
    let mut db = Client::connect(
        &Options::new("127.0.0.1", port)
            .user("admin")
            .secret("pw")
            .connect_timeout(Duration::from_secs(5)),
    )
    .expect("connect");
    let outcome = call(&mut db);
    drop(db);
    let mut requests = Vec::new();
    while let Ok(request) = receiver.recv_timeout(Duration::from_millis(500)) {
        requests.push(serde_json::from_slice(&request).expect("a JSON request"));
    }
    peer.join().expect("peer");
    (requests, outcome)
}

/// A byte string as the wire carries it: a JSON array of integers.
fn bytes(data: &[u8]) -> Value {
    Value::Array(data.iter().map(|b| json!(b)).collect())
}

/// The bytes `query_cached` writes for a result set.
fn cached_rows(columns: &[&str], rows: &[&[&str]]) -> Vec<u8> {
    let payload = json!({
        "__tricore_query_cache__": 1,
        "rows": {"columns": columns, "rows": rows},
    });
    serde_json::to_vec(&payload).unwrap()
}

#[test]
fn a_miss_gets_then_queries_then_sets() {
    let (requests, outcome) = run(
        vec![
            json!({"CacheValue": null}),
            json!({"Rows": {"columns": ["id"], "rows": [["1"], ["2"]]}}),
            json!({"Json": {"set": true}}),
        ],
        |db| {
            db.query_cached(
                "SELECT id FROM t",
                &params![],
                &QueryCacheOptions::new(Duration::from_secs(30)),
            )
        },
    );
    let rows = outcome.expect("rows");
    assert_eq!(rows.columns, vec!["id"]);
    assert_eq!(rows.len(), 2);

    assert_eq!(requests.len(), 3, "a miss is three requests");
    // 1: Cache Get in the query_cache namespace.
    assert_eq!(
        requests[0]["op"]["Cache"]["Get"]["namespace"],
        "query_cache"
    );
    let key = requests[0]["op"]["Cache"]["Get"]["key"].as_str().unwrap();
    assert_eq!(key.len(), 64, "the derived key is a sha-256 hex digest");
    // 2: the SELECT.
    assert_eq!(requests[1]["op"]["Sql"]["Query"]["sql"], "SELECT id FROM t");
    // 3: Cache Set under the same key, with the TTL.
    assert_eq!(requests[2]["op"]["Cache"]["Set"]["key"], key);
    assert_eq!(requests[2]["op"]["Cache"]["Set"]["ttl_ms"], 30_000);
}

#[test]
fn a_hit_returns_without_querying() {
    let (requests, outcome) = run(
        vec![json!({"CacheValue": bytes(&cached_rows(&["id"], &[&["7"]])) })],
        |db| {
            db.query_cached(
                "SELECT id FROM t",
                &params![],
                &QueryCacheOptions::new(Duration::from_secs(30)),
            )
        },
    );
    let rows = outcome.expect("rows");
    assert_eq!(rows.get(0, "id"), Some("7"));
    assert_eq!(requests.len(), 1, "a hit is one request — no query, no set");
    assert_eq!(
        requests[0]["op"]["Cache"]["Get"]["namespace"],
        "query_cache"
    );
}

#[test]
fn force_overwrites_without_reading() {
    let (requests, outcome) = run(
        vec![
            json!({"Rows": {"columns": ["id"], "rows": [["9"]]}}),
            json!({"Json": {"set": true}}),
        ],
        |db| {
            db.query_cached(
                "SELECT id FROM t",
                &params![],
                &QueryCacheOptions::new(Duration::from_secs(30)).force(true),
            )
        },
    );
    outcome.expect("rows");
    assert_eq!(requests.len(), 2, "force skips the Get");
    assert_eq!(requests[0]["op"]["Sql"]["Query"]["sql"], "SELECT id FROM t");
    assert!(requests[1]["op"]["Cache"].get("Set").is_some());
}

#[test]
fn a_different_scope_uses_a_different_key() {
    let get_key = |scope: &str| {
        let (requests, _) = run(
            vec![json!({"CacheValue": bytes(&cached_rows(&["id"], &[]))})],
            |db| {
                db.query_cached(
                    "SELECT id FROM t WHERE tenant = ?",
                    &params!["t"],
                    &QueryCacheOptions::new(Duration::from_secs(30)).scope(scope),
                )
            },
        );
        requests[0]["op"]["Cache"]["Get"]["key"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let a = get_key("tenant-1");
    let b = get_key("tenant-2");
    assert_ne!(a, b, "two scopes must not share a cache slot");
}

#[test]
fn different_bound_values_use_different_keys() {
    let get_key = |value: &str| {
        let (requests, _) = run(
            vec![
                json!({"CacheValue": null}),
                json!({"Rows": {"columns": [], "rows": []}}),
                json!({"Json": {}}),
            ],
            |db| {
                db.query_cached(
                    "SELECT id FROM t WHERE k = ?",
                    &params![value],
                    &QueryCacheOptions::new(Duration::from_secs(30)),
                )
            },
        );
        requests[0]["op"]["Cache"]["Get"]["key"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_ne!(get_key("a"), get_key("b"));
}

#[test]
fn a_poisoned_entry_is_rejected_not_served_as_empty() {
    // A value that is not a tagged result set — an attacker's forged bytes, or
    // an unrelated value sharing the namespace — must raise an error, never a
    // silent empty result the caller would trust.
    for forged in [
        bytes(b"{}"),
        bytes(b"not json at all"),
        bytes(br#"{"columns":["id"],"rows":[["x"]]}"#),
        bytes(br#"{"__tricore_query_cache__":1,"rows":{}}"#),
    ] {
        let (_requests, outcome) = run(vec![json!({"CacheValue": forged})], |db| {
            db.query_cached(
                "SELECT id FROM t",
                &params![],
                &QueryCacheOptions::new(Duration::from_secs(30)),
            )
        });
        let err = outcome.expect_err("a poisoned entry is an error");
        assert!(
            err.message.contains("not a result set"),
            "unexpected message: {}",
            err.message
        );
    }
}

#[test]
fn invalidate_deletes_the_same_key_the_cache_used() {
    // The key the cached read would compute.
    let (read_requests, _) = run(
        vec![json!({"CacheValue": bytes(&cached_rows(&[], &[]))})],
        |db| {
            db.query_cached(
                "SELECT 1",
                &params![],
                &QueryCacheOptions::new(Duration::from_secs(30)).scope("s"),
            )
        },
    );
    let read_key = read_requests[0]["op"]["Cache"]["Get"]["key"]
        .as_str()
        .unwrap()
        .to_string();

    let (del_requests, outcome) = run(vec![json!({"Json": {"deleted": true}})], |db| {
        db.query_cache_invalidate(
            "SELECT 1",
            &params![],
            &QueryCacheOptions::new(Duration::from_secs(30)).scope("s"),
        )
    });
    assert!(outcome.expect("deleted"));
    assert_eq!(del_requests.len(), 1);
    assert_eq!(del_requests[0]["op"]["Cache"]["Delete"]["key"], read_key);
}
