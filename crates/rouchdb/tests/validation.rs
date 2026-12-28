//! Validators (`Plugin::validator`) and users (`Database::as_user`): the
//! checks the local adapters make between planning a write and storing it.

mod backends;

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use backends::{Backend, KINDS};
use rouchdb::*;
use serde_json::{Value, json};

/// What the validator saw of one write.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    new: SeenDoc,
    old: Option<SeenDoc>,
    user: UserContext,
    admins: Vec<String>,
    replicated: bool,
}

/// The parts of a document that the tests compare.
#[derive(Debug, Clone, PartialEq)]
struct SeenDoc {
    id: String,
    rev: Option<String>,
    deleted: bool,
    data: Value,
    attachments: Vec<String>,
}

impl SeenDoc {
    fn of(doc: &Document) -> Self {
        assert!(
            doc.attachments.values().all(|a| a.data.is_none()),
            "a validator only gets attachment metadata"
        );
        let mut attachments: Vec<String> = doc.attachments.keys().cloned().collect();
        attachments.sort();
        Self {
            id: doc.id.clone(),
            rev: doc.rev.as_ref().map(|r| r.to_string()),
            deleted: doc.deleted,
            data: doc.data.clone(),
            attachments,
        }
    }
}

/// Denies a document whose old revision has `"locked": true`, and does what
/// the `"deny"` of the new one says. Records every call.
#[derive(Default)]
struct Policy {
    seen: Mutex<Vec<Seen>>,
}

impl DocValidator for Policy {
    fn validate(&self, write: &Validation<'_>) -> std::result::Result<(), Denial> {
        self.seen.lock().unwrap().push(Seen {
            new: SeenDoc::of(write.new),
            old: write.old.map(SeenDoc::of),
            user: write.user.clone(),
            admins: write.security.admins.names.clone(),
            replicated: write.replicated,
        });
        if write.old.is_some_and(|old| old.data["locked"] == true) {
            return Err(Denial::Forbidden("locked".into()));
        }
        if write.new.attachments.contains_key("secret") {
            return Err(Denial::Forbidden("no secrets".into()));
        }
        match write.new.data["deny"].as_str() {
            Some("forbidden") => Err(Denial::Forbidden("no".into())),
            Some("unauthorized") => Err(Denial::Unauthorized("who?".into())),
            Some("panic") => panic!("a bug in the validator"),
            _ => Ok(()),
        }
    }
}

struct WithValidator(Arc<dyn DocValidator>);

#[async_trait::async_trait]
impl Plugin for WithValidator {
    fn name(&self) -> &str {
        "with-validator"
    }

    fn validator(&self) -> Option<Arc<dyn DocValidator>> {
        Some(self.0.clone())
    }
}

/// A fresh database with a [`Policy`] on each local backend.
fn guarded() -> Vec<(Backend, Arc<Policy>)> {
    KINDS
        .iter()
        .map(|kind| {
            let policy = Arc::new(Policy::default());
            let plugin = Arc::new(WithValidator(policy.clone()));
            let backend = Backend::open(kind, "db").configure(|db| db.with_plugin(plugin));
            (backend, policy)
        })
        .collect()
}

impl Policy {
    /// The calls since the last `take`.
    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }
}

fn doc(json: Value) -> Document {
    Document::from_json(json).unwrap()
}

/// `ok`, or the error and its reason.
fn outcomes(results: &[DocResult]) -> Vec<String> {
    results
        .iter()
        .map(|r| match (&r.error, &r.reason) {
            _ if r.ok => "ok".to_string(),
            (Some(error), Some(reason)) => format!("{error}: {reason}"),
            other => panic!("{other:?}"),
        })
        .collect()
}

async fn edit(db: &Database, docs: Vec<Value>) -> Vec<DocResult> {
    let docs = docs.into_iter().map(doc).collect();
    db.bulk_docs(docs, BulkDocsOptions::new()).await.unwrap()
}

async fn replicate_docs(db: &Database, docs: Vec<Value>) -> Vec<DocResult> {
    let docs = docs.into_iter().map(doc).collect();
    let opts = BulkDocsOptions::replication();
    db.bulk_docs(docs, opts).await.unwrap()
}

const CONFLICT: &str = "conflict: Document update conflict.";

#[tokio::test]
async fn a_batch_is_checked_against_the_state_it_leaves() {
    for (Backend { name, db, .. }, _) in guarded() {
        // The hash of a revision does not depend on the id, so the first
        // revision of `y` is known before it is written.
        let locked = json!({"_id": "x", "locked": true});
        let rev = edit(&db, vec![locked]).await[0].rev.clone().unwrap();
        let results = edit(
            &db,
            vec![
                json!({"_id": "y", "locked": true}),
                json!({"_id": "y", "_rev": rev, "locked": false}),
            ],
        )
        .await;
        assert_eq!(outcomes(&results), ["ok", "forbidden: locked"], "{name}");
        assert_eq!(db.get("y").await.unwrap().data["locked"], true, "{name}");

        // Delete and re-create.
        let results = edit(
            &db,
            vec![
                json!({"_id": "y", "_rev": rev, "_deleted": true}),
                json!({"_id": "y", "free": true}),
            ],
        )
        .await;
        assert_eq!(
            outcomes(&results),
            ["forbidden: locked", CONFLICT],
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_denied_document_leaves_nothing_and_the_others_are_written() {
    for (Backend { name, db, .. }, _) in guarded() {
        let attachment = json!({"a": {"content_type": "text/plain", "data": "aGk="}});
        let results = edit(
            &db,
            vec![
                json!({"_id": "a"}),
                json!({"_id": "b", "deny": "forbidden", "_attachments": attachment}),
                json!({"_id": "c", "deny": "unauthorized"}),
                json!({"_id": "d", "deny": "panic"}),
                json!({"_id": "e", "_attachments": attachment}),
            ],
        )
        .await;
        assert_eq!(
            outcomes(&results),
            [
                "ok",
                "forbidden: no",
                "unauthorized: who?",
                "forbidden: the document validator panicked",
                "ok",
            ],
            "{name}"
        );
        for id in ["b", "c", "d"] {
            let result = db.get(id).await;
            assert!(matches!(result, Err(RouchError::NotFound(_))), "{name}");
        }
        let info = db.info().await.unwrap();
        assert_eq!((info.doc_count, info.update_seq), (2, Seq::Num(2)));
        // The body and the attachments of an accepted one are intact.
        assert_eq!(db.get_attachment("e", "a").await.unwrap(), b"hi", "{name}");

        // The bytes of a denied document are not stored either: a replicated
        // stub that needs them is refused.
        let only_denied = json!({"_id": "f", "deny": "forbidden", "_attachments":
            {"a": {"content_type": "text/plain", "data": "b25seSBoZXJl"}}});
        assert!(!edit(&db, vec![only_denied]).await[0].ok);
        let digest = attachment_digest(b"only here");
        let stub = json!({"_id": "g", "_rev": "1-a", "_attachments":
            {"a": {"content_type": "text/plain", "digest": digest, "stub": true, "length": 9}}});
        let result = &replicate_docs(&db, vec![stub]).await[0];
        assert_eq!(result.error.as_deref(), Some("missing_stub"), "{name}");
    }
}

#[tokio::test]
async fn single_writes_return_the_denial_as_an_error() {
    for (Backend { name, db, .. }, _) in guarded() {
        let result = db.put("a", json!({"deny": "forbidden"})).await;
        assert!(
            matches!(&result, Err(RouchError::Forbidden(reason)) if reason == "no"),
            "{name}: {result:?}"
        );
        let result = db.put("a", json!({"deny": "unauthorized"})).await;
        assert!(matches!(result, Err(RouchError::Unauthorized)), "{name}");
    }
}

#[tokio::test]
async fn the_validator_sees_the_parent_of_an_edit() {
    for (Backend { name, db, .. }, policy) in guarded() {
        let rev1 = db.put("a", json!({"v": 1})).await.unwrap().rev.unwrap();
        let rev2 = db.update("a", &rev1, json!({"v": 2})).await.unwrap();
        let rev2 = rev2.rev.unwrap();
        let rev3 = db.remove("a", &rev2).await.unwrap().rev.unwrap();
        db.put("a", json!({"v": 4})).await.unwrap();

        let seen: Vec<_> = policy
            .take()
            .into_iter()
            .map(|s| {
                assert!(!s.replicated);
                let old = s.old.map(|old| (old.rev.unwrap(), old.data, old.deleted));
                (s.new.rev, s.new.data, s.new.deleted, old)
            })
            .collect();
        assert_eq!(
            seen,
            [
                (None, json!({"v": 1}), false, None),
                (
                    Some(rev1.clone()),
                    json!({"v": 2}),
                    false,
                    Some((rev1.clone(), json!({"v": 1}), false))
                ),
                (
                    Some(rev2.clone()),
                    json!({}),
                    true,
                    Some((rev2, json!({"v": 2}), false))
                ),
                // Re-created without a revision: no old document, as in
                // CouchDB, although it extends the tombstone.
                (None, json!({"v": 4}), false, None),
            ],
            "{name}"
        );

        // Conflicts are found first: the validator is not called.
        for stale in [&rev1, &rev3] {
            let edits = vec![json!({"_id": "a", "_rev": stale, "deny": "panic"})];
            assert_eq!(outcomes(&edit(&db, edits).await), [CONFLICT], "{name}");
        }
        let create = vec![json!({"_id": "a", "deny": "panic"})];
        assert_eq!(outcomes(&edit(&db, create).await), [CONFLICT], "{name}");
        assert_eq!(policy.take(), [], "{name}");
    }
}

#[tokio::test]
async fn attachment_writes_are_validated() {
    for (Backend { name, db, .. }, policy) in guarded() {
        let rev = db.put("a", json!({"v": 1})).await.unwrap().rev.unwrap();
        let put = db.put_attachment("a", "x", &rev, b"hi".to_vec(), "text/plain");
        let rev2 = put.await.unwrap().rev.unwrap();
        policy.take();

        let secret = db.put_attachment("a", "secret", &rev2, b"s".to_vec(), "text/plain");
        let result = secret.await;
        assert!(
            matches!(&result, Err(RouchError::Forbidden(reason)) if reason == "no secrets"),
            "{name}: {result:?}"
        );
        let seen = policy.take().remove(0);
        let old = seen.old.unwrap();
        assert_eq!(seen.new.rev.as_ref(), Some(&rev2), "{name}");
        assert_eq!(old.rev.as_ref(), Some(&rev2), "{name}");
        assert_eq!(seen.new.attachments, ["secret", "x"], "{name}");
        assert_eq!(old.attachments, ["x"], "{name}");
        assert_eq!(seen.new.data, json!({"v": 1}), "{name}");

        let removed = db.remove_attachment("a", "x", &rev2).await.unwrap();
        let seen = policy.take().remove(0);
        assert_eq!(seen.new.attachments, [""; 0], "{name}");
        assert_eq!(seen.old.unwrap().attachments, ["x"], "{name}");

        // A locked document keeps its attachments.
        let rev = removed.rev.unwrap();
        let locked = json!({"locked": true, "_attachments":
            {"x": {"content_type": "text/plain", "data": "aGk="}}});
        let rev = db.update("a", &rev, locked).await.unwrap().rev.unwrap();
        let result = db.remove_attachment("a", "x", &rev).await;
        assert!(matches!(result, Err(RouchError::Forbidden(_))), "{name}");
        let put = db
            .put_attachment("a", "x", &rev, vec![], "text/plain")
            .await;
        assert!(matches!(put, Err(RouchError::Forbidden(_))), "{name}");
        let current = db.get("a").await.unwrap();
        assert_eq!(current.rev.unwrap().to_string(), rev, "{name}");
        assert_eq!(db.get_attachment("a", "x").await.unwrap(), b"hi", "{name}");
    }
}

#[tokio::test]
async fn a_replicated_write_sees_its_nearest_stored_ancestor() {
    for (Backend { name, db, .. }, policy) in guarded() {
        let history = |start: u64, ids: &[&str]| json!({"start": start, "ids": ids});
        let write = |rev: &str, revisions: Option<Value>, body: Value| {
            let mut doc = body;
            doc["_id"] = "a".into();
            doc["_rev"] = rev.into();
            if let Some(revisions) = revisions {
                doc["_revisions"] = revisions;
            }
            vec![doc]
        };
        let old = |policy: &Policy| {
            let mut seen = policy.take();
            assert_eq!(seen.len(), 1, "{name}: {seen:?}");
            let seen = seen.remove(0);
            assert!(seen.replicated);
            (
                seen.new.rev.unwrap(),
                seen.new.data,
                seen.old.map(|old| old.rev.unwrap()),
            )
        };

        // Nothing stored.
        let docs = write("2-b", Some(history(2, &["b", "a"])), json!({"v": 2}));
        assert!(replicate_docs(&db, docs.clone()).await[0].ok, "{name}");
        assert_eq!(old(&policy), ("2-b".into(), json!({"v": 2}), None));

        // Already stored: ignored, and not validated.
        assert!(replicate_docs(&db, docs).await[0].ok, "{name}");
        assert_eq!(policy.take(), [], "{name}");

        // Two generations ahead: the parent is not stored, its parent is.
        let docs = write("4-d", Some(history(4, &["d", "c", "b", "a"])), json!({}));
        assert!(replicate_docs(&db, docs).await[0].ok, "{name}");
        assert_eq!(
            old(&policy),
            ("4-d".into(), json!({}), Some("2-b".into())),
            "{name}"
        );

        // `3-c` is in the tree without a body: a history that ends there is
        // continued by the tree.
        let docs = write("4-x", Some(history(4, &["x", "c"])), json!({}));
        assert!(replicate_docs(&db, docs).await[0].ok, "{name}");
        assert_eq!(old(&policy).2, Some("2-b".into()), "{name}");

        // So is one that consists of the revision alone.
        let docs = write("3-c", None, json!({"late": true}));
        assert!(replicate_docs(&db, docs).await[0].ok, "{name}");
        assert_eq!(old(&policy).2, Some("2-b".into()), "{name}");

        // Without its history, a revision has no known ancestor.
        let docs = write("5-z", None, json!({}));
        assert!(replicate_docs(&db, docs).await[0].ok, "{name}");
        assert_eq!(old(&policy).2, None, "{name}");
        let docs = write("6-w", Some(history(6, &["w", "v", "u"])), json!({}));
        assert!(replicate_docs(&db, docs).await[0].ok, "{name}");
        assert_eq!(old(&policy).2, None, "{name}");

        // A denied one is not stored.
        let docs = write(
            "5-e",
            Some(history(5, &["e", "d"])),
            json!({"deny": "forbidden"}),
        );
        let results = replicate_docs(&db, docs).await;
        assert_eq!(outcomes(&results), ["forbidden: no"], "{name}");
        let revs = std::collections::HashMap::from([("a".to_string(), vec!["5-e".to_string()])]);
        let diff = db.adapter().revs_diff(revs).await.unwrap();
        assert_eq!(diff.results["a"].missing, ["5-e"], "{name}");
    }
}

#[tokio::test]
async fn the_ancestor_is_found_before_the_revision_limit_drops_it() {
    let dir = tempfile::tempdir().unwrap();
    let redb = RedbAdapter::open(dir.path().join("db.redb"), "db").unwrap();
    let adapters: [(&str, Arc<dyn Adapter>); 2] = [
        (
            "memory",
            Arc::new(MemoryAdapter::new("db").with_rev_limit(1)),
        ),
        ("redb", Arc::new(redb.with_rev_limit(1))),
    ];
    for (name, adapter) in adapters {
        let policy = Arc::new(Policy::default());
        let db =
            Database::from_adapter(adapter).with_plugin(Arc::new(WithValidator(policy.clone())));
        let docs = vec![
            json!({"_id": "a", "_rev": "1-a", "locked": true}),
            json!({"_id": "a", "_rev": "3-c", "_revisions": {"start": 3, "ids": ["c", "b", "a"]}}),
        ];
        let results = replicate_docs(&db, docs).await;
        assert_eq!(outcomes(&results), ["ok", "forbidden: locked"], "{name}");

        let rev = db.put("b", json!({"locked": true})).await.unwrap().rev;
        let result = db.update("b", &rev.unwrap(), json!({})).await;
        assert!(matches!(result, Err(RouchError::Forbidden(_))), "{name}");
    }
}

#[tokio::test]
async fn local_documents_are_not_validated() {
    for (Backend { name, db, .. }, policy) in guarded() {
        db.put("_local/a", json!({"deny": "panic"})).await.unwrap();
        db.as_user(UserContext::anonymous())
            .put("_local/b", json!({}))
            .await
            .unwrap();
        assert_eq!(policy.take(), [], "{name}");
        assert!(db.adapter().get_local("a").await.is_ok(), "{name}");
    }
}

#[tokio::test]
async fn design_documents_need_an_admin_and_skip_the_validators() {
    let security = || {
        let mut security = SecurityDocument::default();
        security.admins.names = vec!["ann".into()];
        security.admins.roles = vec!["boss".into()];
        security
    };
    const REASON: &str = "You are not a db or server admin.";
    let refused = |error: &str| vec![format!("{error}: {REASON}")];
    for (Backend { name, db, .. }, policy) in guarded() {
        db.put_security(security()).await.unwrap();
        let no_roles: [&str; 0] = [];
        let cases = [
            (UserContext::server_admin(), vec!["ok".into()]),
            (UserContext::new("root", ["_admin"]), vec!["ok".into()]),
            (UserContext::new("ann", no_roles), vec!["ok".into()]),
            (UserContext::new("bob", ["boss"]), vec!["ok".into()]),
            // As in CouchDB, a user who is logged in is `forbidden`.
            (UserContext::new("bob", ["ann"]), refused("forbidden")),
            (UserContext::anonymous(), refused("unauthorized")),
        ];
        for (i, (user, expected)) in cases.into_iter().enumerate() {
            let as_user = db.as_user(user.clone());
            let id = format!("_design/{i}");
            let edits = vec![json!({"_id": id, "deny": "panic"})];
            let results = edit(&as_user, edits).await;
            assert_eq!(outcomes(&results), expected, "{name}: {user:?}");
            let docs = vec![json!({"_id": id, "_rev": "1-abc", "deny": "panic"})];
            let results = replicate_docs(&as_user, docs).await;
            assert_eq!(outcomes(&results), expected, "{name}: {user:?}");
        }
        assert_eq!(policy.take(), [], "{name}");

        // The rule does not need a validator, and covers attachments.
        let plain = Backend::open(name, "plain").db;
        let rev = plain.put("_design/d", json!({})).await.unwrap().rev;
        let bob = plain.as_user(UserContext::new("bob", no_roles));
        let result = bob
            .put_attachment("_design/d", "a", &rev.unwrap(), vec![1], "text/plain")
            .await;
        assert!(
            matches!(&result, Err(RouchError::Forbidden(reason)) if reason == REASON),
            "{name}: {result:?}"
        );
        assert!(bob.put("a", json!({})).await.is_ok(), "{name}");
        // The handle shares the data.
        assert!(plain.get("a").await.is_ok(), "{name}");
    }
}

#[tokio::test]
async fn the_validator_sees_the_user_and_the_current_security_document() {
    for (Backend { name, db, .. }, policy) in guarded() {
        // Validators run for admins, and the default user is one.
        db.put("a", json!({})).await.unwrap();
        let bob = UserContext::new("bob", ["writer"]);
        let as_bob = db.as_user(bob.clone());
        let mut security = SecurityDocument::default();
        security.admins.names = vec!["ann".into()];
        // Changed after the handle was made.
        db.put_security(security).await.unwrap();
        let rev = as_bob.put("b", json!({})).await.unwrap().rev.unwrap();
        as_bob
            .put_attachment("b", "x", &rev, vec![], "text/plain")
            .await
            .unwrap();
        replicate_docs(&as_bob, vec![json!({"_id": "c", "_rev": "1-a"})]).await;

        let seen: Vec<_> = policy
            .take()
            .into_iter()
            .map(|s| (s.new.id, s.user, s.admins))
            .collect();
        let ann = vec!["ann".to_string()];
        assert_eq!(
            seen,
            [
                ("a".into(), UserContext::server_admin(), vec![]),
                ("b".into(), bob.clone(), ann.clone()),
                ("b".into(), bob.clone(), ann.clone()),
                ("c".into(), bob, ann),
            ],
            "{name}"
        );
    }
}

/// Stops the first write inside the validator until it is told to go on.
struct Pause {
    entered: Mutex<Option<mpsc::Sender<()>>>,
    go_on: Mutex<mpsc::Receiver<()>>,
}

impl DocValidator for Pause {
    fn validate(&self, _: &Validation<'_>) -> std::result::Result<(), Denial> {
        if let Some(entered) = self.entered.lock().unwrap().take() {
            entered.send(()).unwrap();
            self.go_on.lock().unwrap().recv().unwrap();
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_write_gets_between_the_check_and_the_write() {
    for kind in KINDS {
        let (entered_tx, entered) = mpsc::channel();
        let (go_on, go_on_rx) = mpsc::channel();
        let pause = Arc::new(Pause {
            entered: Mutex::new(Some(entered_tx)),
            go_on: Mutex::new(go_on_rx),
        });
        let plain = Backend::open(kind, "db");
        let rev = plain.db.put("a", json!({"v": 1})).await.unwrap().rev;
        let rev = rev.unwrap();
        let Backend { db, .. } = &plain;
        // A second handle, without the validator, to the same adapter.
        let guarded = db
            .as_user(UserContext::server_admin())
            .with_plugin(Arc::new(WithValidator(pause)));
        let other = db.as_user(UserContext::server_admin());

        let first = {
            let rev = rev.clone();
            tokio::spawn(async move { guarded.update("a", &rev, json!({"v": 2})).await })
        };
        tokio::task::spawn_blocking(move || entered.recv().unwrap())
            .await
            .unwrap();
        // The first write is checked and not stored: this one has to wait.
        let mut second =
            tokio::spawn(async move { other.update("a", &rev, json!({"v": 3})).await });
        let waited = tokio::time::timeout(Duration::from_millis(200), &mut second).await;
        assert!(waited.is_err(), "{kind}: {waited:?}");
        go_on.send(()).unwrap();
        first.await.unwrap().unwrap();
        let result = second.await.unwrap();
        assert!(matches!(result, Err(RouchError::Conflict)), "{kind}");
        assert_eq!(db.get("a").await.unwrap().data["v"], 2, "{kind}");
    }
}

/// Removes `deny` before the write, and denies everything in its validator
/// that still has one.
struct Clean(Arc<Policy>);

#[async_trait::async_trait]
impl Plugin for Clean {
    fn name(&self) -> &str {
        "clean"
    }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        for doc in docs {
            doc.data.as_object_mut().unwrap().remove("deny");
        }
        Ok(())
    }

    fn validator(&self) -> Option<Arc<dyn DocValidator>> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn validators_run_after_every_before_write_in_order() {
    for kind in KINDS {
        let (first, second) = (Arc::new(Policy::default()), Arc::new(Policy::default()));
        let Backend { db, .. } = &Backend::open(kind, "db").configure(|db| {
            db.with_plugin(Arc::new(WithValidator(first.clone())))
                .with_plugin(Arc::new(Clean(second.clone())))
        });
        // The first plugin's validator sees what the second plugin wrote.
        db.put("a", json!({"deny": "forbidden"})).await.unwrap();
        assert_eq!(first.take()[0].new.data, json!({}), "{kind}");
        assert_eq!(second.take().len(), 1, "{kind}");

        // Changes to a replicated document are ignored, so it keeps `deny`;
        // the first denial decides.
        let docs = vec![json!({"_id": "b", "_rev": "1-a", "deny": "unauthorized"})];
        let results = replicate_docs(db, docs).await;
        assert_eq!(outcomes(&results), ["unauthorized: who?"], "{kind}");
        assert_eq!((first.take().len(), second.take().len()), (1, 0), "{kind}");
    }
}

#[tokio::test]
async fn replication_into_a_validated_database_reports_the_denied_documents() {
    let source = Database::memory("source");
    for (id, body) in [
        ("a", json!({})),
        ("b", json!({"deny": "forbidden"})),
        ("c", json!({})),
    ] {
        source.put(id, body).await.unwrap();
    }
    for (Backend { name, db, .. }, _) in guarded() {
        let result = db.replicate_from(&source).await.unwrap();
        assert!(!result.ok, "{name}");
        assert_eq!(
            (result.docs_written, result.doc_write_failures),
            (2, 1),
            "{name}"
        );
        assert!(db.get("a").await.is_ok() && db.get("c").await.is_ok());
        assert!(db.get("b").await.is_err(), "{name}");
        // The checkpoint is past the denied document.
        let again = source.replicate_to(&db).await.unwrap();
        assert!(again.ok, "{name}: {:?}", again.errors);
        assert_eq!(again.docs_read, 0, "{name}");

        // As a user without rights, not even with plugins: design documents
        // are denied.
        let plain = Backend::open(name, "plain").db;
        let designs = Database::memory("designs");
        designs.put("_design/x", json!({})).await.unwrap();
        designs.put("y", json!({})).await.unwrap();
        let bob = plain.as_user(UserContext::new("bob", ["writer"]));
        let result = bob.replicate_from(&designs).await.unwrap();
        assert_eq!((result.docs_written, result.doc_write_failures), (1, 1));
        assert!(plain.get("_design/x").await.is_err(), "{name}");
    }
}

/// Changes and rejects replicated documents, which only the second may do.
struct StampAndReject;

#[async_trait::async_trait]
impl Plugin for StampAndReject {
    fn name(&self) -> &str {
        "stamp-and-reject"
    }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        for doc in docs {
            if doc.id == "d" {
                return Err(RouchError::Forbidden("no".into()));
            }
            doc.data["stamp"] = 1.into();
        }
        Ok(())
    }
}

#[tokio::test]
async fn before_write_only_accepts_or_rejects_replicated_documents() {
    for kind in KINDS {
        let Backend { db, .. } =
            &Backend::open(kind, "db").configure(|db| db.with_plugin(Arc::new(StampAndReject)));
        let docs = vec![
            json!({"_id": "d", "_rev": "1-a"}),
            json!({"_id": "e", "_rev": "1-a", "v": 1}),
        ];
        let results = replicate_docs(db, docs).await;
        let failed: Vec<_> = results.into_iter().filter(|r| !r.ok).collect();
        assert_eq!(outcomes(&failed), ["forbidden: no"], "{kind}");
        assert_eq!(failed[0].id, "d", "{kind}");
        assert_eq!(db.get("e").await.unwrap().data, json!({"v": 1}), "{kind}");
        // An ordinary write is changed.
        db.put("f", json!({})).await.unwrap();
        assert_eq!(db.get("f").await.unwrap().data["stamp"], 1, "{kind}");
    }
}

#[tokio::test]
async fn an_adapter_that_cannot_validate_refuses_the_write() {
    // Nothing listens there: a write that was sent would be a network error.
    let url = "http://127.0.0.1:1/db";
    let policy = Arc::new(Policy::default());
    let validated = Database::http(url).with_plugin(Arc::new(WithValidator(policy)));
    let as_user = Database::http(url).as_user(UserContext::anonymous());
    let source = Database::memory("source");
    source.put("a", json!({})).await.unwrap();
    for db in [validated, as_user] {
        let docs = || vec![doc(json!({"_id": "a", "_rev": "1-a"}))];
        let errors = [
            db.put("a", json!({})).await.unwrap_err(),
            db.bulk_docs(docs(), BulkDocsOptions::replication())
                .await
                .unwrap_err(),
            db.put_attachment("a", "x", "1-a", vec![], "text/plain")
                .await
                .unwrap_err(),
            db.remove_attachment("a", "x", "1-a").await.unwrap_err(),
        ];
        for error in errors {
            assert!(
                matches!(&error, RouchError::BadRequest(reason)
                    if reason == "this adapter cannot validate writes"),
                "{error:?}"
            );
        }
    }
}
