//! JSON numbers beyond `i64`/`u64`/`f64`.
//!
//! With the `arbitrary-precision` feature every number is kept exactly as
//! written, through the local adapters (and a reopen), `bulk_get`,
//! replication and CouchDB (which keeps big integers exact too). Without
//! it, integers outside `i64`/`u64` and long decimals go through `f64`:
//! these tests pin both behaviors (CI runs the suite with and without the
//! feature).

mod backends;
mod common;

use backends::{Backend, KINDS};
use common::fresh_remote_db;
use rouchdb::{
    BulkGetItem, Database, FindOptions, IndexDefinition, ReduceFn, SortField, ViewQueryOptions,
    query_view,
};
use serde_json::{Value, json};

const BODY: &str = r#"{"big":18446744073709551616,"neg":-9223372036854775809,"u64":18446744073709551615,"dec":3.141592653589793238462643383279,"small":1.50,"huge":123456789012345678901234567890123456789}"#;

/// The members of `BODY` and their JSON text.
const MEMBERS: [(&str, &str); 6] = [
    ("big", "18446744073709551616"),
    ("neg", "-9223372036854775809"),
    ("u64", "18446744073709551615"),
    ("dec", "3.141592653589793238462643383279"),
    ("small", "1.50"),
    ("huge", "123456789012345678901234567890123456789"),
];

/// Integers that fit neither `i64` nor `u64`.
const BIG_INTEGERS: [&str; 3] = ["big", "neg", "huge"];

fn body() -> serde_json::Value {
    serde_json::from_str(BODY).unwrap()
}

/// Check the numbers of a stored `BODY`: exactly as written with the
/// feature; without it, the big integers became floats and the decimals
/// were rounded to `f64`.
fn check(doc: &serde_json::Value, context: &str) {
    for (key, text) in MEMBERS {
        let got = serde_json::to_string(&doc[key]).unwrap();
        if cfg!(feature = "arbitrary-precision") {
            assert_eq!(got, text, "{context}: {key}");
        } else if BIG_INTEGERS.contains(&key) {
            assert!(doc[key].is_f64(), "{context}: {key} = {got}");
        } else {
            let rounded = match key {
                "dec" => "3.141592653589793",
                "small" => "1.5",
                _ => text,
            };
            assert_eq!(got, rounded, "{context}: {key}");
        }
    }
}

#[tokio::test]
async fn numbers_round_trip_through_local_adapters() {
    for kind in KINDS {
        let b = Backend::open(kind, "numbers");
        b.db.put("n", body()).await.unwrap();
        check(&b.db.get("n").await.unwrap().data, kind);

        let got =
            b.db.adapter()
                .bulk_get(vec![BulkGetItem {
                    id: "n".into(),
                    rev: None,
                }])
                .await
                .unwrap();
        check(got.results[0].docs[0].ok.as_ref().unwrap(), "bulk_get");

        let copy = Backend::open(if kind == "memory" { "redb" } else { "memory" }, "copy");
        assert!(b.db.replicate_to(&copy.db).await.unwrap().ok);
        check(&copy.db.get("n").await.unwrap().data, "replicated");
    }
}

#[tokio::test]
async fn numbers_survive_a_redb_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("n.redb");
    {
        let db = Database::open(&path, "n").unwrap();
        db.put("n", body()).await.unwrap();
    }
    let db = Database::open(&path, "n").unwrap();
    check(&db.get("n").await.unwrap().data, "reopened");
}

/// CouchDB keeps integers of any size exactly (and rounds decimals to
/// doubles): with the feature, big integers go both ways unchanged.
#[tokio::test]
#[ignore = "requires CouchDB"]
async fn big_integers_round_trip_through_couchdb() {
    let url = fresh_remote_db("big_numbers").await;
    let raw = |id: &'static str| {
        let url = format!("{url}/{id}");
        async move { reqwest::get(url).await.unwrap().text().await.unwrap() }
    };
    let remote = Database::http(&url);
    let local = Database::memory("local");
    local.put("pushed", body()).await.unwrap();
    assert!(local.replicate_to(&remote).await.unwrap().ok);
    let pushed = raw("pushed").await;
    let exact = cfg!(feature = "arbitrary-precision");
    for big in ["18446744073709551616", "-9223372036854775809"] {
        assert_eq!(pushed.contains(big), exact, "{pushed}");
    }

    // Written straight to CouchDB, then pulled.
    let resp = reqwest::Client::new()
        .put(format!("{url}/pulled"))
        .body(BODY)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    assert!(local.replicate_from(&remote).await.unwrap().ok);
    let pulled = local.get("pulled").await.unwrap().data;
    let over_http = remote.get("pulled").await.unwrap().data;
    for doc in [&pulled, &over_http] {
        for key in BIG_INTEGERS {
            let text = MEMBERS.iter().find(|(k, _)| *k == key).unwrap().1;
            let got = serde_json::to_string(&doc[key]).unwrap();
            assert_eq!(got == text, exact, "{key}: {got}");
        }
    }
}

// ─── Queries (issue 54) ─────────────────────────────────────────────────────

const TWO_64: &str = "18446744073709551616";
const TWO_64_PLUS_1: &str = "18446744073709551617";

fn num(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// Documents whose `n` are, in order: below `u64::MAX`, 2^64 as an integer
/// and as a float, and 2^64 + 1.
async fn put_big(db: &Database) {
    for (id, n) in [
        ("small", "5"),
        ("int", TWO_64),
        ("float", "18446744073709551616.0"),
        ("next", TWO_64_PLUS_1),
    ] {
        db.put(id, json!({"n": num(n)})).await.unwrap();
    }
}

/// The sorted ids that match a selector on `n`.
async fn find_n(db: &Database, condition: Value) -> Vec<String> {
    let found = db
        .find(FindOptions {
            selector: json!({"n": condition}),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut ids: Vec<String> = found
        .docs
        .iter()
        .map(|d| d["_id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// Selectors on big integers, and the ids that CouchDB finds.
fn big_selectors() -> Vec<(Value, Vec<&'static str>)> {
    let (a, b) = (num(TWO_64), num(TWO_64_PLUS_1));
    vec![
        (json!({"$eq": a}), vec!["float", "int"]),
        (json!({"$eq": b}), vec!["next"]),
        (json!({"$gt": a}), vec!["next"]),
        (json!({"$gte": a}), vec!["float", "int", "next"]),
        (json!({"$lt": b}), vec!["float", "int", "small"]),
        (json!({"$in": [b, 5]}), vec!["next", "small"]),
        // Only integers have a remainder: 2^64 % 10 is 6.
        (json!({"$mod": [10, 6]}), vec!["int"]),
        (json!({"$mod": [10, 7]}), vec!["next"]),
    ]
}

async fn create_n_index(db: &Database) {
    db.create_index(IndexDefinition {
        name: "by-n".into(),
        fields: vec![SortField::Simple("n".into())],
        ..Default::default()
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mango_compares_big_integers_exactly() {
    if !cfg!(feature = "arbitrary-precision") {
        return;
    }
    for indexed in [false, true] {
        let db = Database::memory("big");
        put_big(&db).await;
        if indexed {
            create_n_index(&db).await;
        }
        for (condition, expected) in big_selectors() {
            let found = find_n(&db, condition.clone()).await;
            assert_eq!(found, expected, "{condition}, indexed: {indexed}");
        }
        let sorted = db
            .find(FindOptions {
                selector: json!({"n": {"$ne": num(TWO_64)}}),
                sort: Some(vec![SortField::Simple("n".into())]),
                ..Default::default()
            })
            .await
            .unwrap();
        let ids: Vec<_> = sorted.docs.iter().map(|d| d["_id"].clone()).collect();
        assert_eq!(ids, ["small", "next"]);
    }
}

#[tokio::test]
async fn mango_all_compares_terms_like_erlang() {
    if !cfg!(feature = "arbitrary-precision") {
        return;
    }
    let db = Database::memory("all");
    for (id, n) in [
        ("dec", "[1.50]".to_string()),
        ("big", format!("[{TWO_64}]")),
        ("nested", "[[1.50]]".into()),
    ] {
        db.put(id, json!({"n": num(&n)})).await.unwrap();
    }
    for (all, expected) in [
        ("[1.5]".to_string(), vec!["dec"]),
        (format!("[{TWO_64}]"), vec!["big"]),
        // An element must have the same type, the whole array only the value.
        (format!("[{TWO_64}.0]"), vec![]),
        (format!("[[{TWO_64}.0]]"), vec!["big"]),
        (format!("[[{TWO_64_PLUS_1}]]"), vec![]),
        ("[[1.5]]".into(), vec!["dec", "nested"]),
    ] {
        let found = find_n(&db, json!({"$all": num(&all)})).await;
        assert_eq!(found, expected, "{all}");
    }
}

#[tokio::test]
async fn views_keep_big_integer_keys_apart() {
    if !cfg!(feature = "arbitrary-precision") {
        return;
    }
    let db = Database::memory("views");
    put_big(&db).await;
    let map = |doc: &Value| vec![(doc["n"].clone(), Value::Null)];
    let range = ViewQueryOptions {
        start_key: Some(num(TWO_64_PLUS_1)),
        ..ViewQueryOptions::new()
    };
    let rows = query_view(db.adapter(), &map, None, range).await.unwrap();
    let ids: Vec<_> = rows.rows.iter().map(|r| r.id.as_deref()).collect();
    assert_eq!(ids, [Some("next")]);

    let grouped = ViewQueryOptions {
        reduce: true,
        group: true,
        ..ViewQueryOptions::new()
    };
    let rows = query_view(db.adapter(), &map, Some(&ReduceFn::Count), grouped)
        .await
        .unwrap();
    let counts: Vec<_> = rows.rows.iter().map(|r| r.value.clone()).collect();
    // 5, 2^64 (the integer and the float) and 2^64 + 1.
    assert_eq!(counts, [json!(1), json!(2), json!(1)]);
}

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn mango_on_big_integers_matches_couchdb() {
    if !cfg!(feature = "arbitrary-precision") {
        return;
    }
    let url = fresh_remote_db("big_find").await;
    for indexed in [false, true] {
        let db = Database::http(&url);
        if indexed {
            create_n_index(&db).await;
        } else {
            put_big(&db).await;
        }
        for (condition, expected) in big_selectors() {
            let found = find_n(&db, condition.clone()).await;
            assert_eq!(found, expected, "{condition}, indexed: {indexed}");
        }
    }
}
