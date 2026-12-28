//! Write validation inside the adapters' write path, the counterpart of
//! CouchDB's `validate_doc_update(newDoc, oldDoc, userCtx, secObj)`.
//!
//! A [`WriteContext`] says who writes and which [`DocValidator`]s must
//! accept the write. [`Adapter::write`](crate::adapter::Adapter::write)
//! takes one, and the local adapters call [`WriteGuard::check`] for each
//! document after planning its write and before storing it, in the same lock
//! or transaction, so nothing can change between the check and the write.
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};

use crate::document::{DocResult, Document, Revision, SecurityDocument, SecurityGroup};
use crate::error::{Result, RouchError};
use crate::rev_tree::{RevTree, find_rev_ancestry, rev_exists};
use crate::write::{PlannedWrite, parse_revisions};

/// The role of a server admin.
const ADMIN_ROLE: &str = "_admin";

/// A user, as in CouchDB's `userCtx`.
///
/// `#[non_exhaustive]`: fields may be added in minor releases. Build it with
/// [`UserContext::new`], [`UserContext::server_admin`] or
/// [`UserContext::anonymous`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UserContext {
    /// `None` for an anonymous user (and for the default server admin).
    pub name: Option<String>,
    pub roles: Vec<String>,
}

impl UserContext {
    /// The user `name` with these roles. The role `_admin` makes a server
    /// admin.
    pub fn new<R: Into<String>>(
        name: impl Into<String>,
        roles: impl IntoIterator<Item = R>,
    ) -> Self {
        Self {
            name: Some(name.into()),
            roles: roles.into_iter().map(Into::into).collect(),
        }
    }

    /// A server admin without a name, the user of a `Database` that was not
    /// given another one.
    pub fn server_admin() -> Self {
        Self {
            name: None,
            roles: vec![ADMIN_ROLE.to_string()],
        }
    }

    /// Nobody in particular: no name and no roles.
    pub fn anonymous() -> Self {
        Self {
            name: None,
            roles: Vec::new(),
        }
    }

    /// Whether the user has the role `_admin`.
    pub fn is_server_admin(&self) -> bool {
        self.roles.iter().any(|role| role == ADMIN_ROLE)
    }

    /// Whether the user is a server admin or one of the `admins` of
    /// `security`.
    pub fn is_db_admin(&self, security: &SecurityDocument) -> bool {
        let SecurityGroup { names, roles } = &security.admins;
        self.is_server_admin()
            || self.name.as_ref().is_some_and(|name| names.contains(name))
            || self.roles.iter().any(|role| roles.contains(role))
    }
}

/// Decides whether a document may be written.
///
/// It runs inside the write lock or transaction of the database, so it must
/// be quick and must not use the database: everything it may look at is in
/// the [`Validation`]. A validator that panics denies the document.
pub trait DocValidator: Send + Sync {
    /// `Err` leaves the document unwritten; the other documents of the
    /// batch are not affected.
    fn validate(&self, write: &Validation<'_>) -> std::result::Result<(), Denial>;
}

/// The write a [`DocValidator`] has to decide on.
///
/// `#[non_exhaustive]`: fields may be added in minor releases. To test a
/// validator, build one with [`Validation::new`] and set its fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Validation<'a> {
    /// The document as it will be stored. As in CouchDB, its `rev` is the
    /// parent revision (`None` for a new or re-created document), and its
    /// own revision for a replicated write. The attachments are the final
    /// set, without their data.
    pub new: &'a Document,
    /// The revision that `new` replaces, tombstones included; for a
    /// replicated write, the nearest ancestor whose body is stored.
    ///
    /// `None` for a new document and for one re-created after its deletion.
    /// A replicated write can also omit its history, so `None` does not
    /// prove that the id is new.
    pub old: Option<&'a Document>,
    /// Who writes. Validators run for admins too.
    pub user: &'a UserContext,
    /// The security document at the time of the write.
    pub security: &'a SecurityDocument,
    /// Whether this is a replicated (`new_edits: false`) write.
    pub replicated: bool,
}

impl<'a> Validation<'a> {
    /// A write of `new`, without an old revision and not replicated.
    pub fn new(new: &'a Document, user: &'a UserContext, security: &'a SecurityDocument) -> Self {
        Self {
            new,
            old: None,
            user,
            security,
            replicated: false,
        }
    }
}

/// Why a document may not be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial {
    /// The user may not make this write.
    Forbidden(String),
    /// The user has to log in, or as another user.
    Unauthorized(String),
}

impl Denial {
    fn into_result(self, id: &str) -> DocResult {
        match self {
            Denial::Forbidden(reason) => DocResult::error(id, "forbidden", reason),
            Denial::Unauthorized(reason) => DocResult::error(id, "unauthorized", reason),
        }
    }
}

/// The error of a document write that was denied, or `None` if `result` is
/// not a denial.
///
/// [`RouchError::Unauthorized`] has no text, so the reason of an
/// [`Denial::Unauthorized`] is lost.
pub fn denied_error(result: &DocResult) -> Option<RouchError> {
    match result.error.as_deref()? {
        "forbidden" => Some(RouchError::Forbidden(
            result.reason.clone().unwrap_or_default(),
        )),
        "unauthorized" => Some(RouchError::Unauthorized),
        _ => None,
    }
}

/// Who writes, and what must accept the write.
///
/// Cheap to clone. The default is [`WriteContext::trusted`].
#[derive(Clone, Default)]
pub struct WriteContext {
    /// `None` is [`UserContext::server_admin`].
    user: Option<Arc<UserContext>>,
    /// `None` is no validators.
    validators: Option<Arc<[Arc<dyn DocValidator>]>>,
}

impl WriteContext {
    /// A server admin and no validators: every write is accepted.
    pub fn trusted() -> Self {
        Self::default()
    }

    /// The same context for another user.
    pub fn with_user(mut self, user: UserContext) -> Self {
        self.user = Some(Arc::new(user));
        self
    }

    /// Add a validator, which runs after the ones already there. The first
    /// one that denies a document decides.
    pub fn with_validator(mut self, validator: Arc<dyn DocValidator>) -> Self {
        self.validators = Some(
            self.validators()
                .iter()
                .cloned()
                .chain([validator])
                .collect(),
        );
        self
    }

    pub fn user(&self) -> &UserContext {
        static ADMIN: LazyLock<UserContext> = LazyLock::new(UserContext::server_admin);
        self.user.as_deref().unwrap_or(&ADMIN)
    }

    pub fn validators(&self) -> &[Arc<dyn DocValidator>] {
        self.validators.as_deref().unwrap_or_default()
    }

    /// Whether there is nothing to check: no validators, and a server admin.
    pub fn is_trusted(&self) -> bool {
        self.validators().is_empty() && self.user().is_server_admin()
    }
}

impl std::fmt::Debug for WriteContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteContext")
            .field("user", self.user())
            .field("validators", &self.validators().len())
            .finish()
    }
}

/// Checks the planned writes of one lock or transaction.
pub struct WriteGuard<'a> {
    ctx: &'a WriteContext,
    security: SecurityDocument,
}

impl<'a> WriteGuard<'a> {
    /// `None` if there is nothing to check. `security` has to read the
    /// security document in the lock or transaction of the write.
    pub fn new(
        ctx: &'a WriteContext,
        security: impl FnOnce() -> Result<SecurityDocument>,
    ) -> Result<Option<Self>> {
        if ctx.is_trusted() {
            return Ok(None);
        }
        Ok(Some(Self {
            ctx,
            security: security()?,
        }))
    }

    /// Check a write that is planned and not yet stored; `Some` is the
    /// result of a denied one.
    ///
    /// `base` is what the write builds on, and `load` reads a stored
    /// revision (its attachments without data), or `None` if its body is
    /// not stored.
    ///
    /// The plan is only borrowed: it is unchanged when this returns.
    pub fn check(
        &self,
        plan: &mut PlannedWrite,
        base: &WriteBase,
        mut load: impl FnMut(&Revision) -> Result<Option<Document>>,
    ) -> Result<Option<DocResult>> {
        let user = self.ctx.user();
        if plan.id.starts_with("_design/") {
            // CouchDB does not run the validation functions on these.
            let denial = (!user.is_db_admin(&self.security)).then(|| {
                let reason = "You are not a db or server admin.".to_string();
                match user.name {
                    Some(_) => Denial::Forbidden(reason),
                    None => Denial::Unauthorized(reason),
                }
            });
            return Ok(denial.map(|denial| denial.into_result(&plan.id)));
        }
        if self.ctx.validators().is_empty() {
            return Ok(None);
        }

        let mut old = None;
        for rev in &base.ancestors {
            old = load(rev)?;
            if old.is_some() {
                break;
            }
        }
        // Lend the body and the attachments instead of cloning them.
        let new = Document {
            id: std::mem::take(&mut plan.id),
            rev: base.rev.clone(),
            deleted: plan.deleted,
            data: std::mem::take(&mut plan.data),
            attachments: std::mem::take(&mut plan.attachments),
        };
        let write = Validation {
            new: &new,
            old: old.as_ref(),
            user,
            security: &self.security,
            replicated: base.replicated,
        };
        // An unwinding validator would leave a batch half applied. The
        // validators only get shared references, so nothing here is left in
        // a broken state.
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            self.ctx
                .validators()
                .iter()
                .try_for_each(|validator| validator.validate(&write))
        }))
        .unwrap_or_else(|_| Err(Denial::Forbidden("the document validator panicked".into())));

        plan.id = new.id;
        plan.data = new.data;
        plan.attachments = new.attachments;
        Ok(outcome.err().map(|denial| denial.into_result(&plan.id)))
    }
}

/// What a write builds on, for [`WriteGuard::check`]. Take it before
/// planning the write, which consumes the document and may stem the
/// ancestors away.
#[derive(Debug, Clone)]
pub struct WriteBase {
    /// The revision a validator sees in the new document.
    rev: Option<Revision>,
    /// Candidates for the old document, nearest first.
    ancestors: Vec<Revision>,
    replicated: bool,
}

impl WriteBase {
    /// Of a `new_edits=true` write: the revision that `doc` names. A
    /// document re-created without one has no old document, as in CouchDB,
    /// although it extends the tombstone.
    pub fn of_edit(doc: &Document) -> Self {
        Self {
            rev: doc.rev.clone(),
            ancestors: doc.rev.iter().cloned().collect(),
            replicated: false,
        }
    }

    /// Of a replicated (`new_edits=false`) write: the revisions of its
    /// `_revisions` history that are stored, continued by the stored tree.
    pub fn of_replicated(existing: Option<&RevTree>, doc: &Document) -> Self {
        let rev = doc.rev.clone().map(Revision::normalized);
        let ancestors = match (existing, &rev) {
            (Some(tree), Some(rev)) => stored_ancestors(tree, rev, doc.data.get("_revisions")),
            _ => Vec::new(),
        };
        Self {
            rev,
            ancestors,
            replicated: true,
        }
    }
}

/// The ancestors of `rev` in `tree`, nearest first, according to its
/// `_revisions` and to the tree.
fn stored_ancestors(
    tree: &RevTree,
    rev: &Revision,
    revisions: Option<&serde_json::Value>,
) -> Vec<Revision> {
    // A malformed history is refused when the write is planned.
    let hashes = match revisions.map(parse_revisions) {
        Some(Ok((start, ids))) if start == rev.pos => ids,
        _ => vec![rev.hash.clone()],
    };
    let mut stored: Vec<Revision> = hashes
        .into_iter()
        .zip((0..=rev.pos).rev())
        .filter(|(hash, pos)| rev_exists(tree, *pos, hash))
        .map(|(hash, pos)| Revision::new(pos, hash))
        .collect();
    // The history may be shorter than the branch it extends.
    if let Some(oldest) = stored.last()
        && let Some(chain) = find_rev_ancestry(tree, oldest.pos, &oldest.hash)
    {
        let older = chain.into_iter().zip((0..=oldest.pos).rev()).skip(1);
        stored.extend(older.map(|(hash, pos)| Revision::new(pos, hash)));
    }
    stored.retain(|ancestor| ancestor.pos < rev.pos);
    stored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{ReplicatedWrite, plan_replicated_edit};
    use serde_json::json;

    struct Accept;

    impl DocValidator for Accept {
        fn validate(&self, _: &Validation<'_>) -> std::result::Result<(), Denial> {
            Ok(())
        }
    }

    #[test]
    fn only_a_server_admin_without_validators_is_trusted() {
        let trusted = WriteContext::trusted();
        assert!(trusted.is_trusted());
        assert_eq!(trusted.user(), &UserContext::server_admin());
        assert!(
            trusted
                .clone()
                .with_user(UserContext::new("root", ["_admin"]))
                .is_trusted()
        );
        assert!(
            !trusted
                .clone()
                .with_user(UserContext::new("_admin", ["admin"]))
                .is_trusted()
        );
        let validated = trusted.with_validator(Arc::new(Accept));
        assert!(!validated.is_trusted());
        assert_eq!(
            format!("{validated:?}"),
            r#"WriteContext { user: UserContext { name: None, roles: ["_admin"] }, validators: 1 }"#
        );
        // The security document is only read when it is needed.
        let trusted = WriteContext::trusted();
        let guard = WriteGuard::new(&trusted, || panic!("read"));
        assert!(guard.unwrap().is_none());
    }

    #[test]
    fn denied_error_only_maps_denials() {
        let error = |error: &str| denied_error(&DocResult::error("a", error, "why"));
        assert!(matches!(error("forbidden"), Some(RouchError::Forbidden(r)) if r == "why"));
        assert!(matches!(
            error("unauthorized"),
            Some(RouchError::Unauthorized)
        ));
        assert!(error("conflict").is_none());
        assert!(denied_error(&DocResult::ok("a", "1-a")).is_none());
    }

    #[test]
    fn a_new_validation_has_no_old_document() {
        let doc = Document::from_json(json!({"_id": "a"})).unwrap();
        let (user, security) = (UserContext::anonymous(), SecurityDocument::default());
        let write = Validation::new(&doc, &user, &security);
        assert!(write.old.is_none() && !write.replicated);
        assert_eq!(write.new.id, "a");
    }

    fn doc(rev: &str, ids: &[&str]) -> Document {
        let rev: Revision = rev.parse().unwrap();
        let mut json = json!({"_id": "a", "_rev": rev.to_string()});
        if !ids.is_empty() {
            json["_revisions"] = json!({"start": rev.pos, "ids": ids});
        }
        Document::from_json(json).unwrap()
    }

    fn ancestors(tree: &RevTree, doc: &Document) -> Vec<String> {
        let base = WriteBase::of_replicated(Some(tree), doc);
        assert_eq!(base.rev, doc.rev);
        base.ancestors.iter().map(|rev| rev.to_string()).collect()
    }

    #[test]
    fn ancestors_come_from_the_history_and_then_from_the_tree() {
        let stored = doc("4-d", &["d", "c", "b", "a"]);
        let Ok(ReplicatedWrite::Write(plan)) = plan_replicated_edit(None, stored, false, 1000)
        else {
            panic!("not planned");
        };
        let tree = plan.tree;
        let all = ["4-d", "3-c", "2-b", "1-a"];
        for (doc, expected) in [
            (doc("5-e", &["e", "d", "c", "b", "a"]), &all[..]),
            // The tree goes further back than the history.
            (doc("5-e", &["e", "d"]), &all[..]),
            // Revisions that are not stored are left out.
            (doc("6-f", &["f", "e", "d", "c"]), &all[..]),
            (doc("4-x", &["x", "c"]), &all[1..]),
            (doc("3-c", &[]), &all[2..]),
            (doc("1-a", &["a"]), &[]),
            // No known revision.
            (doc("5-e", &[]), &[]),
            (doc("5-e", &["e", "x", "y"]), &[]),
            // The same hash in another generation is another revision.
            (doc("6-e", &["e", "d", "c"]), &[]),
        ] {
            assert_eq!(ancestors(&tree, &doc), expected, "{doc:?}");
        }
        let base = WriteBase::of_replicated(None, &doc("2-b", &["b", "a"]));
        assert!(base.ancestors.is_empty() && base.replicated);
    }
}
