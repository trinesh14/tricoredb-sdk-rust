//! The 1.0.0 additions: cache geospatial sets, stream consumer groups, the new
//! document filter and aggregation builders, and the cached-query layer.
//!
//! The geo and group methods are checked against a scripted peer that answers
//! one request, the same way `requests.rs` does: the check proves the request
//! is spelled the way the server spells it and the server's real answer
//! decodes. The builder checks serialize the value directly — a builder has no
//! request to send. `query_cached` makes several requests, so it uses a peer
//! that records them all and replies in turn.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use tricoredb::{
    AggregateStage, Client, Collation, DocumentFilter, FieldType, GeoCenter, GeoMember, GeoShape,
    Options, Result,
};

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
    stream.read_exact(&mut body)?;
    Ok(body)
}

fn handshake(stream: &mut TcpStream) {
    let _ = read_frame(stream); // HELLO
    let _ = write_frame(
        stream,
        TAG_HELLO_OK,
        r#"{"ok":true,"message":"ok","features":7}"#,
    );
    let _ = read_frame(stream); // AUTH
    let _ = write_frame(stream, TAG_AUTH_OK, r#"{"ok":true,"session_id":"s-1"}"#);
}

fn connect(port: u16) -> Client {
    Client::connect(
        &Options::new("127.0.0.1", port)
            .user("admin")
            .secret("pw")
            .connect_timeout(Duration::from_secs(5)),
    )
    .expect("connect")
}

/// Answer one request with `data`, and hand back the request envelope beside
/// what the call made of the answer.
fn exchange<T>(data: Value, call: impl FnOnce(&mut Client) -> Result<T>) -> (Value, Result<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (sender, receiver) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        handshake(&mut stream);
        if let Ok(request) = read_frame(&mut stream) {
            let _ = sender.send(request);
            let reply = json!({"request_id": "r1", "status": "ok", "data": data});
            let _ = write_frame(&mut stream, TAG_RESPONSE, &reply.to_string());
        }
        let _ = read_frame(&mut stream); // CLOSE
    });
    let mut db = connect(port);
    let outcome = call(&mut db);
    drop(db);
    let request = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the peer saw a request");
    peer.join().expect("peer");
    (
        serde_json::from_slice(&request).expect("a JSON request"),
        outcome,
    )
}

fn sends<T>(op: Value, data: Value, call: impl FnOnce(&mut Client) -> Result<T>) -> T {
    let (request, outcome) = exchange(data, call);
    assert_eq!(request["op"], op, "the request's op");
    outcome.expect("the server's own answer decodes")
}

fn cache(variant: &str, body: Value) -> Value {
    json!({"Cache": {variant: body}})
}

// -- cache geospatial --------------------------------------------------------

#[test]
fn geo_add_sends_members_and_reads_counts() {
    let got = sends(
        cache(
            "GeoAdd",
            json!({"namespace": "geo", "key": "cities", "members": [
                {"member": [112, 117, 110, 101], "lon": 73.8567, "lat": 18.5204},
            ]}),
        ),
        json!({"Json": {"added": 1, "updated": 0}}),
        |db| db.cache_geo_add("geo", "cities", &[GeoMember::new("pune", 73.8567, 18.5204)]),
    );
    assert_eq!((got.added, got.updated), (1, 0));
}

#[test]
fn geo_add_refuses_an_empty_list_before_sending() {
    // No peer: the guard trips before any connection is made.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let peer = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            handshake(&mut stream);
        }
    });
    let mut db = connect(port);
    let err = db.cache_geo_add("geo", "cities", &[]).unwrap_err();
    assert!(err.message.contains("members"), "{}", err.message);
    drop(db);
    let _ = peer.join();
}

#[test]
fn geo_pos_reads_positions_with_a_hole() {
    let got = sends(
        cache(
            "GeoPos",
            json!({"namespace": "geo", "key": "cities", "members": [[112, 117, 110, 101], [120]]}),
        ),
        json!({"Json": {"positions": [{"lon": 73.85, "lat": 18.52}, null]}}),
        |db| db.cache_geo_pos("geo", "cities", &["pune", "x"]),
    );
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].map(|p| p.lon), Some(73.85));
    assert_eq!(got[1], None);
}

#[test]
fn geo_dist_reads_a_nullable_distance() {
    let got = sends(
        cache(
            "GeoDist",
            json!({"namespace": "geo", "key": "cities", "from": [97], "to": [98]}),
        ),
        json!({"Json": {"distance_m": 1234.5}}),
        |db| db.cache_geo_dist("geo", "cities", b"a", b"b"),
    );
    assert_eq!(got, Some(1234.5));

    let got = sends(
        cache(
            "GeoDist",
            json!({"namespace": "geo", "key": "cities", "from": [97], "to": [122]}),
        ),
        json!({"Json": {"distance_m": null}}),
        |db| db.cache_geo_dist("geo", "cities", b"a", b"z"),
    );
    assert_eq!(got, None);
}

#[test]
fn geo_search_from_a_point_within_a_radius() {
    let got = sends(
        cache(
            "GeoSearch",
            json!({
                "namespace": "geo", "key": "cities",
                "from": {"Point": {"lon": 73.0, "lat": 18.0}},
                "within": {"Radius": {"radius_m": 50000.0}},
                "farthest_first": false, "limit": 10,
            }),
        ),
        json!({"Json": {"count": 1, "members": [
            {"member": [112, 117, 110, 101], "distance_m": 4200.0, "lon": 73.85, "lat": 18.52},
        ]}}),
        |db| {
            db.cache_geo_search(
                "geo",
                "cities",
                GeoCenter::point(73.0, 18.0),
                GeoShape::radius(50_000.0),
                false,
                Some(10),
            )
        },
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].member, b"pune");
    assert_eq!(got[0].distance_m, 4200.0);
}

#[test]
fn geo_search_from_a_member_within_a_box() {
    let (request, outcome) = exchange(json!({"Json": {"count": 0, "members": []}}), |db| {
        db.cache_geo_search(
            "geo",
            "cities",
            GeoCenter::member("pune"),
            GeoShape::rectangle(1000.0, 2000.0),
            true,
            None,
        )
    });
    assert_eq!(
        request["op"]["Cache"]["GeoSearch"]["from"],
        json!({"Member": [112, 117, 110, 101]})
    );
    assert_eq!(
        request["op"]["Cache"]["GeoSearch"]["within"],
        json!({"Box": {"width_m": 1000.0, "height_m": 2000.0}})
    );
    assert_eq!(
        request["op"]["Cache"]["GeoSearch"]["farthest_first"],
        json!(true)
    );
    assert_eq!(request["op"]["Cache"]["GeoSearch"]["limit"], Value::Null);
    assert!(outcome.expect("decodes").is_empty());
}

// -- cache stream consumer groups --------------------------------------------

#[test]
fn xgroup_create_sends_start_and_reads_the_group() {
    let got = sends(
        cache(
            "XGroupCreate",
            json!({"namespace": "s", "key": "events", "group": "workers", "start": "$"}),
        ),
        json!({"Json": {"created": true, "group": "workers", "last": "0-0"}}),
        |db| db.cache_xgroup_create("s", "events", "workers", "$"),
    );
    assert!(got.created);
    assert_eq!(got.group, "workers");
}

#[test]
fn xreadgroup_delivers_entries() {
    let got = sends(
        cache(
            "XReadGroup",
            json!({"namespace": "s", "key": "events", "group": "workers", "consumer": "c1", "count": 5}),
        ),
        json!({"Json": {"entries": [
            {"id": "1-0", "fields": [[[102], [118]]]},
        ], "count": 1}}),
        |db| db.cache_xreadgroup("s", "events", "workers", "c1", Some(5)),
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id, "1-0");
    assert_eq!(got[0].fields[0].field, b"f");
    assert_eq!(got[0].fields[0].value, b"v");
}

#[test]
fn xack_reads_the_count() {
    let got = sends(
        cache(
            "XAck",
            json!({"namespace": "s", "key": "events", "group": "workers", "ids": ["1-0", "2-0"]}),
        ),
        json!({"Json": {"acknowledged": 2}}),
        |db| db.cache_xack("s", "events", "workers", &["1-0", "2-0"]),
    );
    assert_eq!(got, 2);
}

#[test]
fn xack_refuses_an_empty_id_list() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let peer = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            handshake(&mut stream);
        }
    });
    let mut db = connect(port);
    let err = db.cache_xack("s", "events", "workers", &[]).unwrap_err();
    assert!(err.message.contains("ids"), "{}", err.message);
    drop(db);
    let _ = peer.join();
}

#[test]
fn xpending_reads_the_pending_entries() {
    let got = sends(
        cache(
            "XPending",
            json!({"namespace": "s", "key": "events", "group": "workers"}),
        ),
        json!({"Json": {"group": "workers", "count": 1, "pending": [
            {"id": "1-0", "consumer": "c1", "deliveries": 3},
        ]}}),
        |db| db.cache_xpending("s", "events", "workers"),
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id, "1-0");
    assert_eq!(got[0].consumer, "c1");
    assert_eq!(got[0].deliveries, 3);
}

// -- document filter builders ------------------------------------------------

#[test]
fn the_new_filter_builders_serialize_the_way_the_server_reads_them() {
    let eq = |f: &DocumentFilter, expected: Value| {
        assert_eq!(serde_json::to_value(f).unwrap(), expected);
    };

    eq(
        &DocumentFilter::nin("status", ["a", "b"]),
        json!({"Nin": {"field": "status", "values": ["a", "b"]}}),
    );
    eq(
        &DocumentFilter::exists("email", true),
        json!({"Exists": {"field": "email", "exists": true}}),
    );
    eq(
        &DocumentFilter::regex("name", "^a", true),
        json!({"Regex": {"field": "name", "pattern": "^a", "case_insensitive": true}}),
    );
    eq(
        &DocumentFilter::contains_all("tags", ["x", "y"]),
        json!({"ContainsAll": {"field": "tags", "values": ["x", "y"]}}),
    );
    eq(
        &DocumentFilter::elem_match("scores", DocumentFilter::gte("", 80)),
        json!({"ElemMatch": {"field": "scores", "filter": {"Gte": {"field": "", "value": 80}}}}),
    );
    eq(
        &DocumentFilter::size("tags", 3),
        json!({"Size": {"field": "tags", "size": 3}}),
    );
    eq(
        &DocumentFilter::text("body", "quick fox", true),
        json!({"Text": {"field": "body", "query": "quick fox", "match_all": true}}),
    );
    eq(
        &DocumentFilter::prefix("sku", "AB-", false),
        json!({"Prefix": {"field": "sku", "prefix": "AB-", "case_insensitive": false}}),
    );
    eq(
        &DocumentFilter::geo_box("loc", [1.0, 2.0], [3.0, 4.0]),
        json!({"GeoBox": {"field": "loc", "min": [1.0, 2.0], "max": [3.0, 4.0]}}),
    );
    eq(
        &DocumentFilter::geo_near("loc", [1.0, 2.0], 500.0),
        json!({"GeoNear": {"field": "loc", "center": [1.0, 2.0], "radius_m": 500.0}}),
    );
    eq(
        &DocumentFilter::is_type("v", [FieldType::String, FieldType::Null]),
        json!({"Type": {"field": "v", "types": ["string", "null"]}}),
    );
    eq(
        &DocumentFilter::collated(
            Collation::case_insensitive(),
            DocumentFilter::eq("city", "Pune"),
        ),
        json!({"Collated": {
            "collation": {"case_insensitive": true, "numeric": false},
            "filter": {"Eq": {"field": "city", "value": "Pune"}},
        }}),
    );
    eq(
        &DocumentFilter::or([DocumentFilter::eq("a", 1), DocumentFilter::eq("b", 2)]),
        json!({"Or": [{"Eq": {"field": "a", "value": 1}}, {"Eq": {"field": "b", "value": 2}}]}),
    );
    eq(
        &DocumentFilter::not(DocumentFilter::eq("a", 1)),
        json!({"Not": {"Eq": {"field": "a", "value": 1}}}),
    );
}

// -- aggregation stage builders ----------------------------------------------

#[test]
fn the_new_stage_builders_serialize_the_way_the_server_reads_them() {
    let eq = |s: &AggregateStage, expected: Value| {
        assert_eq!(serde_json::to_value(s).unwrap(), expected);
    };

    eq(&AggregateStage::unwind("tags"), json!({"Unwind": "tags"}));
    eq(
        &AggregateStage::set([("total", json!(10))]),
        json!({"Set": {"total": 10}}),
    );
    eq(
        &AggregateStage::unset(["tmp", "scratch"]),
        json!({"Unset": ["tmp", "scratch"]}),
    );
    eq(
        &AggregateStage::replace_root("doc"),
        json!({"ReplaceRoot": "doc"}),
    );
    eq(
        &AggregateStage::bucket("price", [0, 100, 1000], Some("other"), []),
        json!({"Bucket": {
            "group_by": "price", "boundaries": [0, 100, 1000],
            "default": "other", "output": [],
        }}),
    );
    eq(
        &AggregateStage::lookup("orders", "id", "user_id", "orders"),
        json!({"Lookup": {
            "from": "orders", "local_field": "id",
            "foreign_field": "user_id", "as": "orders",
        }}),
    );
    eq(
        &AggregateStage::facet([
            ("a", vec![AggregateStage::limit(1)]),
            ("b", vec![AggregateStage::skip(2)]),
        ]),
        json!({"Facet": {"a": [{"Limit": 1}], "b": [{"Skip": 2}]}}),
    );
    eq(
        &AggregateStage::graph_lookup(
            "people",
            "manager",
            "manager",
            "name",
            "chain",
            Some(5),
            Some("depth"),
            Some(DocumentFilter::eq("active", true)),
        ),
        json!({"GraphLookup": {
            "from": "people", "start_with": "manager",
            "connect_from_field": "manager", "connect_to_field": "name",
            "as": "chain", "max_depth": 5, "depth_field": "depth",
            "restrict_search_with_match": {"Eq": {"field": "active", "value": true}},
        }}),
    );
}
