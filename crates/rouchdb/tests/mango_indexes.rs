//! Identity and lifetime of Mango indexes on the local adapters: an index
//! belongs to one design document (issue 41) and to one database, which
//! `destroy()` replaces with a new one (issue 40).

mod backends;

use std::collections::HashMap;
use std::sync::Arc;

use backends::backends;
use rouchdb::{
    Adapter, Database, FindOptions, IndexDefinition, IndexInfo, MemoryAdapter, RedbAdapter,
    RouchError, SortField,
};
use serde_json::{Value, json};

fn directed(field: &str, direction: &str) -> SortField {
    SortField::WithDirection(HashMap::from([(field.to_string(), direction.to_string())]))
}

/// Create the index and return the result (`"created"` or `"exists"`).
async fn create(db: &Database, ddoc: Option<&str>, name: &str, fields: Vec<SortField>) -> String {
    let response = db
        .create_index(IndexDefinition {
            name: name.into(),
            fields,
            ddoc: ddoc.map(Into::into),
        })
        .await
        .unwrap();
    assert_eq!(response.name, name);
    response.result
}

async fn create_on(db: &Database, ddoc: Option<&str>, name: &str, field: &str) -> String {
    create(db, ddoc, name, vec![SortField::Simple(field.into())]).await
}

fn query(selector: Value) -> FindOptions {
    FindOptions {
        selector,
        ..Default::default()
    }
}

async fn find_ids(db: &Database, selector: Value) -> Vec<String> {
    let mut ids: Vec<String> = db
        .find(query(selector))
        .await
        .unwrap()
        .docs
        .iter()
        .map(|d| d["_id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

/// `(ddoc, name)` of every index.
async fn listed(db: &Database) -> Vec<(Option<String>, String)> {
    let pair = |i: IndexInfo| (i.ddoc, i.name);
    db.get_indexes().await.into_iter().map(pair).collect()
}

/// `(ddoc, name)` of the index a query would use.
async fn explained(db: &Database, selector: Value) -> (Option<String>, String) {
    let index = db.explain(query(selector)).await.index;
    (index.ddoc, index.name)
}

fn in_ddoc(ddoc: &str, name: &str) -> (Option<String>, String) {
    (Some(ddoc.into()), name.into())
}

fn full_scan() -> (Option<String>, String) {
    (None, "_all_docs".into())
}

// ─── Destroyed databases (issue 40) ─────────────────────────────────────────

async fn put_all(db: &Database, ids: &[&str]) {
    for id in ids {
        db.put(id, json!({"n": 1})).await.unwrap();
    }
}

/// Two handles on one database, for each local adapter.
fn shared_databases(dir: &tempfile::TempDir) -> [(Database, Database); 2] {
    let adapters: [Arc<dyn Adapter>; 2] = [
        Arc::new(MemoryAdapter::new("shared")),
        Arc::new(RedbAdapter::open(dir.path().join("db.redb"), "shared").unwrap()),
    ];
    adapters.map(|adapter| {
        (
            Database::from_adapter(adapter.clone()),
            Database::from_adapter(adapter),
        )
    })
}

/// Index `old`, replace the database with one holding `new` by calling
/// `destroy` on the shared adapter (which the `Database` does not see), and
/// check that the index does not outlive it.
async fn check_reset(db: &Database, other: Option<&Database>, old: &[&str], new: &[&str]) {
    let context = format!("{old:?} {new:?}");
    let all = json!({"n": 1});
    put_all(db, old).await;
    assert_eq!(create_on(db, None, "by-n", "n").await, "created");
    assert_eq!(find_ids(db, all.clone()).await, old, "{context}");

    if let Some(other) = other {
        other.destroy().await.unwrap();
        put_all(other, new).await;
    } else {
        db.adapter().destroy().await.unwrap();
        put_all(db, new).await;
    }

    assert_eq!(find_ids(db, all.clone()).await, new, "{context}");
    assert_eq!(listed(db).await, [], "{context}");
    assert_eq!(create_on(db, None, "by-n", "n").await, "created");
    assert_eq!(find_ids(db, all).await, new, "{context}");
    db.destroy().await.unwrap();
}

#[tokio::test]
async fn indexes_do_not_outlive_a_database_destroyed_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    for (db, other) in &shared_databases(&dir) {
        for other in [None, Some(other)] {
            // The new sequence is below, equal to and above the index's.
            check_reset(db, other, &["a", "b", "c"], &["x"]).await;
            check_reset(db, other, &["a", "b"], &["x", "y"]).await;
            check_reset(db, other, &["a"], &["x", "y", "z"]).await;
            check_reset(db, other, &["a"], &[]).await;
        }
    }
}

#[tokio::test]
async fn index_operations_ignore_indexes_of_a_destroyed_database() {
    for backend in backends("reset") {
        let db = &backend.db;
        let reset = || async {
            assert_eq!(create_on(db, None, "by-n", "n").await, "created");
            db.adapter().destroy().await.unwrap();
        };
        reset().await;
        assert_eq!(listed(db).await, []);
        reset().await;
        assert_eq!(explained(db, json!({"n": 1})).await, full_scan());
        // `create_index` sees "by-n" as gone right after the reset.
        reset().await;
        assert_eq!(create_on(db, None, "by-n", "n").await, "created");
        assert_eq!(create_on(db, None, "by-n", "n").await, "exists");
        db.adapter().destroy().await.unwrap();
        let error = db.delete_index("by-n").await.unwrap_err();
        assert!(matches!(error, RouchError::NotFound(_)), "{error:?}");
        reset().await;
        let error = db.delete_index_in(None, "by-n").await.unwrap_err();
        assert!(matches!(error, RouchError::NotFound(_)), "{error:?}");
    }
}

// ─── Design documents (issue 41) ────────────────────────────────────────────

#[tokio::test]
async fn design_documents_can_share_an_index_name() {
    for backend in backends("ddocs") {
        let db = &backend.db;
        db.put("a", json!({"n": 1, "t": "x"})).await.unwrap();
        db.put("b", json!({"n": 2, "t": "y"})).await.unwrap();
        assert_eq!(create_on(db, Some("dd2"), "by-x", "t").await, "created");
        assert_eq!(create_on(db, Some("dd1"), "by-x", "n").await, "created");
        assert_eq!(create_on(db, None, "by-x", "z").await, "created");

        assert_eq!(
            listed(db).await,
            [
                (None, "by-x".to_string()),
                in_ddoc("_design/dd1", "by-x"),
                in_ddoc("_design/dd2", "by-x"),
            ]
        );
        assert_eq!(
            explained(db, json!({"n": 1})).await,
            in_ddoc("_design/dd1", "by-x")
        );
        assert_eq!(
            explained(db, json!({"t": "y"})).await,
            in_ddoc("_design/dd2", "by-x")
        );
        assert_eq!(find_ids(db, json!({"n": 1})).await, ["a"]);
        assert_eq!(find_ids(db, json!({"t": "y"})).await, ["b"]);
    }
}

#[tokio::test]
async fn an_equivalent_definition_already_exists() {
    let db = Database::memory("same");
    let two = |a: SortField, b: SortField| vec![a, b];
    let simple = |field: &str| SortField::Simple(field.into());
    let fields = two(simple("a"), directed("b", "desc"));
    assert_eq!(
        create(&db, Some("dd"), "i", fields.clone()).await,
        "created"
    );
    for (ddoc, fields) in [
        ("dd", fields.clone()),
        ("_design/dd", fields),
        ("dd", two(directed("a", "asc"), directed("b", "desc"))),
    ] {
        assert_eq!(create(&db, Some(ddoc), "i", fields).await, "exists");
    }
    // Other direction, order or number of fields.
    for fields in [
        two(simple("a"), simple("b")),
        two(simple("b"), simple("a")),
        vec![simple("b")],
        two(simple("b"), simple("a")),
    ] {
        assert_eq!(create(&db, Some("dd"), "i", fields).await, "created");
    }
    assert_eq!(listed(&db).await, [in_ddoc("_design/dd", "i")]);
}

#[tokio::test]
async fn a_new_definition_replaces_the_index() {
    for backend in backends("replace") {
        let db = &backend.db;
        db.put("a", json!({"n": 1, "t": "x"})).await.unwrap();
        for ddoc in [Some("dd"), None] {
            assert_eq!(create_on(db, ddoc, "i", "n").await, "created");
            assert_eq!(create_on(db, ddoc, "i", "t").await, "created");
            let id = ddoc.map(|d| format!("_design/{d}"));
            assert_eq!(listed(db).await, [(id.clone(), "i".to_string())]);
            assert_eq!(explained(db, json!({"n": 1})).await, full_scan());
            assert_eq!(explained(db, json!({"t": "x"})).await, (id, "i".into()));
            assert_eq!(find_ids(db, json!({"n": 1})).await, ["a"]);
            assert_eq!(find_ids(db, json!({"t": "x"})).await, ["a"]);
            db.delete_index("i").await.unwrap();
        }
    }
}

#[tokio::test]
async fn delete_index_refuses_an_ambiguous_name() {
    let db = Database::memory("delete");
    for ddoc in [None, Some("dd1"), Some("dd2")] {
        create_on(&db, ddoc, "i", "n").await;
    }
    create_on(&db, Some("dd1"), "other", "n").await;

    let error = db.delete_index("i").await.unwrap_err();
    assert!(matches!(error, RouchError::BadRequest(_)), "{error:?}");
    let error = db.delete_index("nope").await.unwrap_err();
    assert!(matches!(error, RouchError::NotFound(_)), "{error:?}");
    let error = db.delete_index_in(Some("dd3"), "i").await.unwrap_err();
    assert!(matches!(error, RouchError::NotFound(_)), "{error:?}");
    assert_eq!(listed(&db).await.len(), 4);

    db.delete_index_in(Some("_design/dd1"), "i").await.unwrap();
    db.delete_index_in(None, "i").await.unwrap();
    assert_eq!(
        listed(&db).await,
        [in_ddoc("_design/dd2", "i"), in_ddoc("_design/dd1", "other")]
    );
    db.delete_index("i").await.unwrap();
    assert_eq!(listed(&db).await, [in_ddoc("_design/dd1", "other")]);
}
