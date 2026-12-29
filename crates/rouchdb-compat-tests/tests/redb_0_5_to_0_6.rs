//! Files written by the rouchdb 0.5 release, read by this version.
//!
//! 0.5 writes its files with redb 2, whose format redb 4 refuses, so:
//! - this version refuses 0.5 files unless asked to upgrade them, without
//!   touching them;
//! - the upgrade keeps every document, revision, attachment and local
//!   document, after a backup that 0.5 still opens;
//! - 0.5 does not open upgraded files, and does not damage them.

use std::collections::BTreeSet;
use std::path::Path;

use rouchdb_adapter_redb::{OpenOptions, RedbAdapter, StoredFormat, UpgradePolicy};
use rouchdb_core::adapter::Adapter;
use rouchdb_core::error::RouchError;
use rouchdb05_core::adapter::Adapter as Adapter05;
use rouchdb05_core::document as doc05;
use rouchdb05_redb::RedbAdapter as RedbAdapter05;
use serde_json::{Value, json};

async fn write(db: &RedbAdapter05, doc: Value, new_edits: bool) -> String {
    let options = if new_edits {
        doc05::BulkDocsOptions::new()
    } else {
        doc05::BulkDocsOptions::replication()
    };
    let doc = doc05::Document::from_json(doc).unwrap();
    let results = db.bulk_docs(vec![doc], options).await.unwrap();
    assert!(results[0].ok, "{:?}", results[0]);
    results[0].rev.clone().unwrap()
}

/// Fill a database using everything 0.5 stores.
async fn fill(db: &RedbAdapter05) {
    // A history whose old revisions keep their bodies.
    let mut rev = write(db, json!({"_id": "history", "v": 0}), true).await;
    for v in 1..5 {
        let doc = json!({"_id": "history", "_rev": rev, "v": v});
        rev = write(db, doc, true).await;
    }
    // Conflicts, one of them deleted.
    let parent = "a".repeat(32);
    for (leaf, deleted) in [("b", false), ("c", false), ("d", true)] {
        let leaf = leaf.repeat(32);
        let doc = json!({
            "_id": "conflicts", "_rev": format!("2-{leaf}"), "_deleted": deleted, "leaf": leaf,
            "_revisions": {"start": 2, "ids": [leaf, parent]},
        });
        write(db, doc, false).await;
    }
    // A deleted document.
    let rev = write(db, json!({"_id": "deleted", "v": 1}), true).await;
    let tombstone = json!({"_id": "deleted", "_rev": rev, "_deleted": true, "why": "old"});
    write(db, tombstone, true).await;
    // Attachments: two on one document, large and empty, then replaced.
    let rev = write(db, json!({"_id": "files", "v": 1}), true).await;
    let mut rev = rev;
    let large = b"0123456789abcdef".repeat(100_000);
    for (name, bytes) in [
        ("large", &large[..]),
        ("empty", b""),
        ("large", b"small now"),
    ] {
        let result = db
            .put_attachment("files", name, &rev, bytes.to_vec(), "text/plain")
            .await
            .unwrap();
        rev = result.rev.unwrap();
    }
    // Local documents, the security document and awkward ids.
    db.put_local("checkpoint", json!({"last_seq": 7}))
        .await
        .unwrap();
    let mut security = doc05::SecurityDocument::default();
    security.admins.names.push("alice".into());
    db.put_security(security).await.unwrap();
    for i in 0..300 {
        let doc = json!({"_id": format!("ñ/{i:04} \u{1F600}"), "text": "x".repeat(i)});
        write(db, doc, true).await;
    }
}

/// Everything readable in a database, through the API of its version.
macro_rules! facts {
    ($db:expr, $core:ident) => {{
        use $core::document::{
            AllDocsOptions, BulkGetItem, ChangesOptions, ChangesStyle, GetAttachmentOptions,
            GetOptions,
        };
        let db = $db;
        let changes = ChangesOptions {
            style: ChangesStyle::AllDocs,
            ..Default::default()
        };
        let changes = db.changes(changes).await.unwrap();
        let mut docs = Vec::new();
        let mut attachments = 0;
        for change in &changes.results {
            let ids = change.changes.iter().map(|c| c.rev.clone());
            let mut revs: BTreeSet<String> = ids.collect();
            for leaf in revs.clone() {
                // Its ancestors too: 0.5 keeps their bodies until a compaction.
                let options = GetOptions {
                    rev: Some(leaf),
                    revs_info: true,
                    ..Default::default()
                };
                let doc = db.get(&change.id, options).await.unwrap();
                for info in doc.data["_revs_info"].as_array().unwrap() {
                    if info["status"] == "available" {
                        revs.insert(info["rev"].as_str().unwrap().into());
                    }
                }
            }
            for rev in revs {
                let options = GetOptions {
                    rev: Some(rev.clone()),
                    revs: true,
                    ..Default::default()
                };
                let doc = db.get(&change.id, options).await.unwrap();
                for (name, meta) in &doc.attachments {
                    let options = GetAttachmentOptions {
                        rev: Some(rev.clone()),
                    };
                    let bytes = db.get_attachment(&change.id, name, options).await.unwrap();
                    assert_eq!($core::document::attachment_digest(&bytes), meta.digest);
                    attachments += 1;
                }
                docs.push(doc.to_json());
            }
            let item = BulkGetItem {
                id: change.id.clone(),
                rev: None,
            };
            let found = db.bulk_get(vec![item]).await.unwrap();
            docs.push(serde_json::to_value(&found.results).unwrap());
        }
        assert!(attachments >= 5, "{attachments}");
        let info = db.info().await.unwrap();
        let all = db.all_docs(AllDocsOptions::new()).await.unwrap();
        let rows: Vec<Value> = all
            .rows
            .iter()
            .map(|row| json!([row.key, row.value.as_ref().unwrap().rev]))
            .collect();
        json!({
            "id": db.id().await.unwrap(),
            "counts": [info.doc_count, info.doc_del_count],
            "update_seq": info.update_seq,
            "all_docs": rows,
            "changes": serde_json::to_value(&changes.results).unwrap(),
            "docs": docs,
            "local": db.get_local("checkpoint").await.unwrap(),
            "security": serde_json::to_value(db.get_security().await.unwrap()).unwrap(),
        })
    }};
}

async fn facts_0_5(path: &Path) -> Value {
    let db = RedbAdapter05::open(path, "compat").unwrap();
    let mut facts = facts!(&db, rouchdb05_core);
    without_inline_length_and_stub(&mut facts["docs"]);
    facts
}

/// 0.5 sends `length` and `"stub": false` with the data of an attachment;
/// later versions do not, like CouchDB.
fn without_inline_length_and_stub(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(without_inline_length_and_stub),
        Value::Object(map) => {
            if map.contains_key("data") && map.get("stub") == Some(&json!(false)) {
                map.remove("length");
                map.remove("stub");
            }
            map.values_mut().for_each(without_inline_length_and_stub);
        }
        _ => {}
    }
}

/// 0.5 must fail to open the file, and leave it exactly as it was.
fn assert_0_5_refuses(path: &Path) {
    let before = std::fs::read(path).unwrap();
    // Its version of redb does not know the file format, and panics.
    let opened = std::panic::catch_unwind(|| RedbAdapter05::open(path, "compat").is_ok());
    assert!(!matches!(opened, Ok(true)), "0.5 opened a newer file");
    let after = std::fs::read(path).unwrap();
    assert!(after == before, "0.5 wrote to a newer file");
}

#[tokio::test]
async fn a_0_5_file_is_refused_then_upgraded_with_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.redb");
    fill(&RedbAdapter05::open(&path, "compat").unwrap()).await;
    let expected = facts_0_5(&path).await;
    let original = std::fs::read(&path).unwrap();

    // Refused, saying how to upgrade, and not modified.
    let error = RedbAdapter::open(&path, "compat").err().unwrap();
    assert!(matches!(error, RouchError::UpgradeRequired { .. }));
    let error = error.to_string();
    assert!(error.contains("rouchdb migrate"), "{error}");
    let dry = RedbAdapter::inspect_upgrade(&path).unwrap();
    assert_eq!((dry.from, dry.upgraded), (StoredFormat::V05, false));
    assert!(std::fs::read(&path).unwrap() == original, "modified");

    // Upgraded: everything reads the same.
    let options = OpenOptions::new().upgrade(UpgradePolicy::WithBackup(None));
    let db = RedbAdapter::open_with(&path, "compat", options).unwrap();
    let backup = db.upgrade_report().unwrap().backup.clone().unwrap();
    assert_eq!(backup, dir.path().join("app.redb.rouchdb-0.5.bak"));
    assert_eq!(facts!(&db, rouchdb_core), expected);

    // And it can be written to.
    let doc = json!({"_id": "new"});
    let doc = rouchdb_core::document::Document::from_json(doc).unwrap();
    let options = rouchdb_core::document::BulkDocsOptions::new();
    assert!(db.bulk_docs(vec![doc], options).await.unwrap()[0].ok);
    drop(db);
    assert_0_5_refuses(&path);

    // The backup is the original file, and 0.5 reads it.
    assert!(std::fs::read(&backup).unwrap() == original);
    let mut from_backup = facts_0_5(&backup).await;
    // The id depends on the path too.
    from_backup["id"] = expected["id"].clone();
    assert_eq!(from_backup, expected);
}

#[tokio::test]
async fn a_new_file_is_refused_by_0_5() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.redb");
    drop(RedbAdapter::open(&path, "new").unwrap());
    assert_0_5_refuses(&path);
    RedbAdapter::open(&path, "new").unwrap();
}

/// The two versions see each other's locks: neither opens a file that the
/// other has open.
#[tokio::test]
async fn a_file_in_use_by_the_other_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.redb");
    let old = RedbAdapter05::open(&path, "app").unwrap();
    let error = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap_err();
    assert!(error.to_string().contains("already open"), "{error}");
    drop(old);
    RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
    let _db = RedbAdapter::open(&path, "app").unwrap();
    let error = RedbAdapter05::open(&path, "app").err().unwrap();
    assert!(error.to_string().contains("already open"), "{error}");
}
