//! Integration tests for new PouchDB parity features against CouchDB.
//! These require a running CouchDB instance:
//!   docker compose up -d
//!   cargo test -p rouchdb --test parity_http -- --ignored

mod common;

use common::fresh_remote_db;
use rouchdb::{
    AllDocsOptions, ChangesOptions, ChangesStreamOptions, Database, FindOptions, IndexDefinition,
    ReplicationOptions, SortField,
};
use std::time::Duration;

// =========================================================================
// db.explain() on HTTP
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn explain_on_http_without_index() {
    let url = fresh_remote_db("explain").await;
    let db = Database::http(&url);

    db.put("doc1", serde_json::json!({"name": "Alice", "age": 30}))
        .await
        .unwrap();

    let explanation = db
        .explain(FindOptions {
            selector: serde_json::json!({"age": {"$gt": 20}}),
            ..Default::default()
        })
        .await;

    // Should fall back to _all_docs since no Mango index
    assert_eq!(explanation.index.name, "_all_docs");
}

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn explain_on_http_with_index() {
    let url = fresh_remote_db("explain_idx").await;
    let db = Database::http(&url);

    db.put("doc1", serde_json::json!({"name": "Alice", "age": 30}))
        .await
        .unwrap();

    db.create_index(IndexDefinition {
        name: String::new(),
        fields: vec![SortField::Simple("age".into())],
        ddoc: None,
    })
    .await
    .unwrap();

    let explanation = db
        .explain(FindOptions {
            selector: serde_json::json!({"age": {"$gt": 20}}),
            ..Default::default()
        })
        .await;

    assert_eq!(explanation.index.name, "idx-age");
    assert_eq!(explanation.index.index_type, "json");
}

// =========================================================================
// Design documents on HTTP
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn design_doc_crud_on_http() {
    let url = fresh_remote_db("ddoc").await;
    let db = Database::http(&url);

    let ddoc = rouchdb::DesignDocument {
        id: "_design/myapp".into(),
        rev: None,
        views: {
            let mut v = std::collections::HashMap::new();
            v.insert(
                "by_type".into(),
                rouchdb::ViewDef {
                    map: "function(doc) { emit(doc.type, 1); }".into(),
                    reduce: Some("_count".into()),
                    ..Default::default()
                },
            );
            v
        },
        filters: std::collections::HashMap::new(),
        validate_doc_update: None,
        shows: std::collections::HashMap::new(),
        lists: std::collections::HashMap::new(),
        updates: std::collections::HashMap::new(),
        language: Some("javascript".into()),
        ..Default::default()
    };

    let result = db.put_design(ddoc).await.unwrap();
    assert!(result.ok);

    let retrieved = db.get_design("myapp").await.unwrap();
    assert_eq!(retrieved.id, "_design/myapp");
    assert!(retrieved.views.contains_key("by_type"));

    // Delete
    let rev = retrieved.rev.unwrap();
    let del = db.delete_design("myapp", &rev).await.unwrap();
    assert!(del.ok);

    // Should be gone
    assert!(db.get_design("myapp").await.is_err());
}

// =========================================================================
// Security document on HTTP
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn security_document_round_trips_on_http() {
    let url = fresh_remote_db("security").await;
    let db = Database::http(&url);

    let wanted = serde_json::json!({
        "admins": {"names": ["ann"], "roles": ["ops"]},
        "members": {"names": [], "roles": ["_admin", "staff"]},
    });
    db.put_security(serde_json::from_value(wanted.clone()).unwrap())
        .await
        .unwrap();
    let stored = db.get_security().await.unwrap();
    assert_eq!(serde_json::to_value(&stored).unwrap(), wanted);
}

// =========================================================================
// Replication with since override (HTTP)
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn replication_since_override_http() {
    let url = fresh_remote_db("repl_since").await;
    let remote = Database::http(&url);
    let local = Database::memory("local");

    remote
        .put("doc1", serde_json::json!({"v": 1}))
        .await
        .unwrap();
    remote
        .put("doc2", serde_json::json!({"v": 2}))
        .await
        .unwrap();
    remote
        .put("doc3", serde_json::json!({"v": 3}))
        .await
        .unwrap();

    // CouchDB (q=2) orders the feed by shard, so whatever followed the
    // first entry is what a replication from its seq must bring.
    let changes = remote.changes(ChangesOptions::default()).await.unwrap();
    let mut expected: Vec<String> = changes.results[1..].iter().map(|c| c.id.clone()).collect();
    expected.sort();

    let result = rouchdb::replicate(
        remote.adapter(),
        local.adapter(),
        ReplicationOptions {
            since: Some(changes.results[0].seq.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(result.ok, "{:?}", result.errors);
    assert_eq!((result.docs_read, result.docs_written), (2, 2));
    let ids: Vec<String> = local
        .all_docs(AllDocsOptions::new())
        .await
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r.key)
        .collect();
    assert_eq!(ids, expected);
}

// =========================================================================
// Replication without checkpoint (HTTP)
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn replication_no_checkpoint_http() {
    let url = fresh_remote_db("repl_nockpt").await;
    let remote = Database::http(&url);
    let local = Database::memory("local");

    local
        .put("doc1", serde_json::json!({"v": 1}))
        .await
        .unwrap();

    let result = local
        .replicate_to_with_opts(
            &remote,
            ReplicationOptions {
                checkpoint: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(result.ok);
    assert_eq!(result.docs_written, 1);

    let doc = remote.get("doc1").await.unwrap();
    assert_eq!(doc.data["v"], 1);

    // No checkpoint was stored on either side.
    let rep_id = rouchdb_replication::Checkpointer::new(
        &local.adapter().id().await.unwrap(),
        &remote.adapter().id().await.unwrap(),
        "nofilter",
    )
    .replication_id()
    .to_string();
    for db in [&local, &remote] {
        let cp = db.adapter().get_local(&rep_id).await;
        assert!(
            matches!(cp, Err(rouchdb::RouchError::NotFound(_))),
            "{cp:?}"
        );
    }
}

// =========================================================================
// allDocs with conflicts option on HTTP
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn all_docs_conflicts_http() {
    let url = fresh_remote_db("alldocs_conflicts").await;
    let db = Database::http(&url);

    // doc1 gets two branches under 1-aaa (2-ccc wins); doc2 has one.
    for (id, ids) in [
        ("doc1", ["bbb", "aaa"]),
        ("doc1", ["ccc", "aaa"]),
        ("doc2", ["ddd", "aaa"]),
    ] {
        let doc = rouchdb::Document::from_json(serde_json::json!({
            "_id": id,
            "_rev": format!("2-{}", ids[0]),
            "_revisions": {"start": 2, "ids": ids},
        }))
        .unwrap();
        db.bulk_docs(vec![doc], rouchdb::BulkDocsOptions::replication())
            .await
            .unwrap();
    }

    let result = db
        .all_docs(AllDocsOptions {
            include_docs: true,
            conflicts: true,
            ..AllDocsOptions::new()
        })
        .await
        .unwrap();

    let rows: Vec<(String, String, serde_json::Value)> = result
        .rows
        .iter()
        .map(|r| {
            let doc = r.doc.as_ref().unwrap();
            (
                r.key.clone(),
                r.rev().unwrap().to_string(),
                doc["_conflicts"].clone(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "doc1".to_string(),
                "2-ccc".to_string(),
                serde_json::json!(["2-bbb"])
            ),
            (
                "doc2".to_string(),
                "2-ddd".to_string(),
                serde_json::Value::Null
            ),
        ]
    );
}

// =========================================================================
// Live changes on HTTP with events
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn live_changes_events_http() {
    let url = fresh_remote_db("ch_events").await;
    let db = Database::http(&url);

    db.put("doc1", serde_json::json!({"v": 1})).await.unwrap();

    let (mut rx, handle) = db.live_changes_events(ChangesStreamOptions {
        include_docs: true,
        poll_interval: Duration::from_millis(200),
        ..Default::default()
    });

    let mut got_change = false;
    let timeout = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Some(rouchdb::ChangesEvent::Change(ce)) => {
                        assert_eq!(ce.id, "doc1");
                        got_change = true;
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
            _ = &mut timeout => break,
        }
    }

    assert!(got_change);
    handle.cancel();
}

// =========================================================================
// Mango find with index on HTTP
// =========================================================================

#[tokio::test]
#[ignore = "requires CouchDB"]
async fn mango_find_with_index_http() {
    let url = fresh_remote_db("mango_idx").await;
    let db = Database::http(&url);

    db.put(
        "alice",
        serde_json::json!({"name": "Alice", "age": 30, "type": "user"}),
    )
    .await
    .unwrap();
    db.put(
        "bob",
        serde_json::json!({"name": "Bob", "age": 25, "type": "user"}),
    )
    .await
    .unwrap();
    db.put(
        "charlie",
        serde_json::json!({"name": "Charlie", "age": 35, "type": "user"}),
    )
    .await
    .unwrap();

    // Create index
    db.create_index(IndexDefinition {
        name: String::new(),
        fields: vec![SortField::Simple("age".into())],
        ddoc: None,
    })
    .await
    .unwrap();

    // Find using index
    let result = db
        .find(FindOptions {
            selector: serde_json::json!({"age": {"$gte": 30}}),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(result.docs.len(), 2);
    assert_eq!(result.warning, None);
}

/// #77: a local database warns about the same queries as CouchDB, in the
/// same words, and an `http()` database passes on CouchDB's warning.
#[tokio::test]
#[ignore = "requires CouchDB"]
async fn find_warns_without_an_index_like_couchdb() {
    let url = fresh_remote_db("find_warning").await;
    let (remote, local) = (Database::http(&url), Database::memory("local"));
    for db in [&remote, &local] {
        db.put("a", serde_json::json!({"kind": "x", "n": 1}))
            .await
            .unwrap();
    }
    let mut warnings = Vec::new();
    for indexed in [false, true] {
        for db in [&remote, &local] {
            if indexed {
                db.create_index(IndexDefinition {
                    name: "by-kind".into(),
                    fields: vec![SortField::Simple("kind".into())],
                    ddoc: Some("idx".into()),
                })
                .await
                .unwrap();
            }
        }
        for selector in [
            serde_json::json!({"kind": "x"}),
            serde_json::json!({"n": 1}),
            serde_json::json!({}),
            serde_json::json!({"_id": "a"}),
            serde_json::json!({"$and": []}),
        ] {
            let opts = FindOptions {
                selector: selector.clone(),
                ..Default::default()
            };
            let expected = remote.find(opts.clone()).await.unwrap().warning;
            let got = local.find(opts).await.unwrap().warning;
            assert_eq!(got, expected, "{selector} indexed: {indexed}");
            warnings.push(got.is_some());
        }
    }
    let (without, with) = warnings.split_at(5);
    assert_eq!(without, [true, true, true, true, false]);
    assert_eq!(with, [false, true, true, true, false]);
}

/// #76: the local adapters embed documents with the same attachments as
/// CouchDB, as stubs and with their data.
#[tokio::test]
#[ignore = "requires CouchDB"]
async fn embedded_docs_have_attachments_like_couchdb() {
    let url = fresh_remote_db("embedded_atts").await;
    let doc = serde_json::json!({
        "k": 1,
        "_attachments": {"a.txt": {"content_type": "text/plain", "data": "aGVsbG8="}}
    });
    let mut seen = Vec::new();
    for db in [Database::http(&url), Database::memory("local")] {
        db.put("d", doc.clone()).await.unwrap();
        let mut docs = Vec::new();
        for attachments in [false, true] {
            let opts = AllDocsOptions {
                include_docs: true,
                attachments,
                ..AllDocsOptions::new()
            };
            docs.push(db.all_docs(opts).await.unwrap().rows.remove(0).doc.unwrap());
            let opts = ChangesOptions {
                include_docs: true,
                attachments,
                ..Default::default()
            };
            docs.push(
                db.changes(opts)
                    .await
                    .unwrap()
                    .results
                    .remove(0)
                    .doc
                    .unwrap(),
            );
        }
        let opts = FindOptions {
            selector: serde_json::json!({"k": 1}),
            ..Default::default()
        };
        docs.push(db.find(opts).await.unwrap().docs.remove(0));

        // The digest depends on whether CouchDB compresses the data.
        let atts: Vec<_> = docs
            .into_iter()
            .map(|mut doc| {
                let att = doc["_attachments"]["a.txt"].as_object_mut().unwrap();
                att.remove("digest").unwrap();
                serde_json::Value::Object(att.clone())
            })
            .collect();
        assert_eq!(atts[0]["stub"], true);
        assert_eq!(atts[2]["data"], "aGVsbG8=");
        seen.push(atts);
    }
    assert_eq!(seen[0], seen[1]);
}
