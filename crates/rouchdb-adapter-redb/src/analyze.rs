//! What the upgrade of a file written by rouchdb 0.4 or earlier (or by a
//! development build of 0.5) has to do. The file is only read, with redb 2.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;

use redb2::{Database, ReadOnlyTable, ReadTransaction, ReadableTable, TableDefinition, TableError};
use rouchdb_core::merge::merge_tree;
use rouchdb_core::rev_tree::root_to_leaf;

use super::upgrade::{DiscardedRevision, StoredFormat, UpgradeReport, push_sample};
use super::*;

// The tables of `lib.rs`, for redb 2.
pub(crate) const DOC_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("docs");
pub(crate) const REV_DATA_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("rev_data");
pub(crate) const CHANGES_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("changes");
pub(crate) const LOCAL_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("local_docs");
pub(crate) const ATTACHMENT_TABLE: TableDefinition<&str, &[u8]> =
    TableDefinition::new("attachments");
pub(crate) const LEGACY_META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");

/// Everything the upgrade writes, worked out by [`analyze`].
pub(crate) struct Plan {
    /// The new metadata record (counts, schema).
    pub(crate) meta: MetaRecord,
    /// The other entries of the old metadata table (the security document
    /// of development builds).
    pub(crate) meta_entries: Vec<(String, Vec<u8>)>,
    /// Legacy attachment keys (`doc_id\0name`) and the digest of their bytes.
    pub(crate) rekey: Vec<(String, String)>,
    pub(crate) locals: Vec<LocalMove>,
    /// Documents whose revision tree changes (upper-case ids), re-encoded.
    pub(crate) doc_rewrites: Vec<(String, Vec<u8>)>,
    pub(crate) bodies: Vec<BodyMove>,
}

/// A `_local/` document stored as an ordinary document.
pub(crate) struct LocalMove {
    pub(crate) id: String,
    /// Its entry in the local store, unless it was deleted.
    pub(crate) local: Option<(String, Vec<u8>)>,
    pub(crate) body_keys: Vec<String>,
    /// Its change entry, if it still owns that sequence.
    pub(crate) change_seq: Option<u64>,
}

/// Stored bodies whose key holds an upper-case revision id: the bytes of
/// `keep` are stored under `to` (the lower-case key) and every key in
/// `remove` is deleted.
pub(crate) struct BodyMove {
    pub(crate) keep: String,
    pub(crate) to: String,
    pub(crate) remove: Vec<String>,
}

/// Open a table of an older file for reading; a table the file lacks reads
/// as empty (`None`). The upgrade creates it.
fn open_old<K: redb2::Key + 'static, V: redb2::Value + 'static>(
    txn: &ReadTransaction,
    def: TableDefinition<K, V>,
) -> Result<Option<ReadOnlyTable<K, V>>> {
    match txn.open_table(def) {
        Ok(table) => Ok(Some(table)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(RouchError::DatabaseError(e.to_string())),
    }
}

/// [`rev_data_keys`] for a table of redb 2.
fn body_keys(revs: &StrTable, doc_id: &str) -> Result<Vec<String>> {
    let (start, end) = rev_data_range(doc_id);
    let mut keys = Vec::new();
    for entry in db_err!(revs.range(start.as_str()..end.as_str()))? {
        let (key, _) = db_err!(entry)?;
        if is_rev_data_key_of(&start, key.value()) {
            keys.push(key.value().to_string());
        }
    }
    Ok(keys)
}

/// An error for a record the upgrade cannot decode. The upgrade stops
/// rather than skip data; nothing is changed.
fn corrupt(path: &Path, what: String, e: impl fmt::Display) -> RouchError {
    RouchError::DatabaseError(format!(
        "cannot upgrade {}: {} cannot be decoded ({}). Nothing was changed. Repair or \
         remove that record with the rouchdb version that wrote the file, then retry",
        path.display(),
        what,
        e
    ))
}

/// The version to use to fix a file the upgrade refuses.
fn writer(from: StoredFormat) -> &'static str {
    match from {
        StoredFormat::Legacy => "rouchdb 0.4",
        _ => "the rouchdb development build that wrote the file",
    }
}

/// `rev` (`pos-hash`) with a 32-digit hexadecimal hash in lower case.
fn normalize_rev_str(rev: &str) -> Cow<'_, str> {
    match rev.split_once('-') {
        Some((pos, hash)) => match normalize_rev_hash(hash) {
            Cow::Owned(lower) => Cow::Owned(format!("{pos}-{lower}")),
            Cow::Borrowed(_) => Cow::Borrowed(rev),
        },
        None => Cow::Borrowed(rev),
    }
}

/// Work out the upgrade from a read transaction: nothing is written.
pub(crate) fn analyze(
    db: &Database,
    path: &Path,
    schema: u32,
    from: StoredFormat,
    report: &mut UpgradeReport,
) -> Result<Plan> {
    let txn = db_err!(db.begin_read())?;

    // Every entry of the old metadata table: the metadata record, and the
    // security document of development builds.
    let mut meta_entries = Vec::new();
    let mut meta_bytes = None;
    {
        let table = db_err!(txn.open_table(LEGACY_META_TABLE))?;
        for entry in db_err!(table.iter())? {
            let (key, value) = db_err!(entry)?;
            if key.value() == META_KEY {
                meta_bytes = Some(value.value().to_vec());
            } else {
                meta_entries.push((key.value().to_string(), value.value().to_vec()));
            }
        }
    }
    let meta_bytes =
        meta_bytes.ok_or_else(|| RouchError::DatabaseError("missing metadata".into()))?;
    let mut meta: MetaRecord = serde_json::from_slice(&meta_bytes)
        .map_err(|e| corrupt(path, "the metadata record".into(), e))?;

    let docs = open_old(&txn, DOC_TABLE)?;
    let revs = open_old(&txn, REV_DATA_TABLE)?;
    let changes = open_old(&txn, CHANGES_TABLE)?;
    let locals_table = open_old(&txn, LOCAL_TABLE)?;
    let atts = open_old(&txn, ATTACHMENT_TABLE)?;

    // Schema 0 -> 1: attachment bytes were stored under `doc_id\0name` (so a
    // later write of the same name overwrote the bytes older revisions point
    // at). Each entry is re-keyed by its digest, which is what revision
    // metadata references. The bytes are read one entry at a time.
    let mut rekey = Vec::new();
    let mut new_digests = HashSet::new();
    if schema < 1
        && let Some(atts) = &atts
    {
        for entry in db_err!(atts.iter())? {
            let (key, value) = db_err!(entry)?;
            if key.value().contains('\0') {
                let digest = attachment_digest(value.value());
                new_digests.insert(digest.clone());
                rekey.push((key.value().to_string(), digest));
            }
        }
    }
    report.attachments_rekeyed = rekey.len() as u64;
    let has_bytes = |digest: &str| -> Result<bool> {
        Ok(new_digests.contains(digest)
            || match &atts {
                Some(atts) => db_err!(atts.get(digest))?.is_some(),
                None => false,
            })
    };

    let (locals, moved_bodies) = plan_local_moves(
        path,
        from,
        docs.as_ref(),
        revs.as_ref(),
        changes.as_ref(),
        locals_table.as_ref(),
        report,
    )?;

    let (bodies, mut duplicates) =
        plan_body_moves(path, docs.as_ref(), revs.as_ref(), &moved_bodies, report)?;
    // Where each post-upgrade body key reads its bytes from.
    let body_source: HashMap<&str, &str> = bodies
        .iter()
        .map(|m| (m.to.as_str(), m.keep.as_str()))
        .collect();

    // Every document: its revision tree after the upgrade, then the counts
    // and the facts about attachments and old revisions.
    meta.doc_count = 0;
    meta.doc_del_count = 0;
    let mut doc_rewrites = Vec::new();
    let mut leaf_digests: HashSet<String> = HashSet::new();
    let mut old_only_candidates: Vec<(String, HashSet<String>)> = Vec::new();
    if let Some(docs) = &docs {
        for entry in db_err!(docs.iter())? {
            let (key, value) = db_err!(entry)?;
            let id = key.value();
            if id.starts_with("_local/") {
                continue; // moved above
            }
            let (tree, seq) = decode_doc_record(value.value())
                .map_err(|e| corrupt(path, format!("the record of document {:?}", id), e))?;
            let tree = match normalize_doc_tree(&tree, id, &mut duplicates, report) {
                Some(normalized) => {
                    doc_rewrites.push((id.to_string(), encode_doc_record(&normalized, seq)?));
                    normalized
                }
                None => tree,
            };
            meta.adjust_counts(None, Some(is_deleted(&tree)));

            let leaves: HashSet<String> = collect_leaves(&tree)
                .iter()
                .map(|l| l.rev_string())
                .collect();
            let mut old_digests = HashSet::new();
            let mut missing = false;
            let mut seen = HashSet::new();
            let body_keys = match &revs {
                Some(revs) => body_keys(revs, id)?,
                None => Vec::new(),
            };
            for body_key in body_keys {
                let rev = normalize_rev_str(&body_key[id.len() + 1..]).into_owned();
                if !seen.insert(rev.clone()) {
                    continue; // another spelling of a revision already read
                }
                let target = rev_data_key(id, &rev);
                let source = body_source
                    .get(target.as_str())
                    .copied()
                    .unwrap_or(body_key.as_str());
                let guard = match &revs {
                    Some(revs) => db_err!(revs.get(source))?,
                    None => None,
                }
                .ok_or_else(|| RouchError::DatabaseError("body vanished".into()))?;
                let record: RevAttachmentsRecord =
                    serde_json::from_slice(guard.value()).map_err(|e| {
                        corrupt(path, format!("the body of {:?} revision {}", id, rev), e)
                    })?;
                let is_leaf = leaves.contains(&rev);
                if !is_leaf {
                    report.old_revision_bodies += 1;
                }
                for att in record.attachments.into_values() {
                    if !has_bytes(&att.digest)? {
                        report.missing_attachment_refs += 1;
                        missing = true;
                    } else if is_leaf {
                        leaf_digests.insert(att.digest);
                    } else {
                        old_digests.insert(att.digest);
                    }
                }
            }
            if missing {
                report.docs_with_missing_attachments_count += 1;
                push_sample(&mut report.docs_with_missing_attachments, id);
            }
            if !old_digests.is_empty() {
                old_only_candidates.push((id.to_string(), old_digests));
            }
        }
    }

    // Compaction keeps the bytes any leaf of any document references.
    for (id, digests) in old_only_candidates {
        if digests.iter().any(|d| !leaf_digests.contains(d)) {
            report.docs_with_old_only_attachments_count += 1;
            push_sample(&mut report.docs_with_old_only_attachments, &id);
        }
    }
    report.case_duplicate_revs_merged = duplicates.len() as u64;
    report.doc_count = meta.doc_count;
    report.doc_del_count = meta.doc_del_count;
    meta.schema = SCHEMA_VERSION;

    Ok(Plan {
        meta,
        meta_entries,
        rekey,
        locals,
        doc_rewrites,
        bodies,
    })
}

type StrTable = ReadOnlyTable<&'static str, &'static [u8]>;

/// rouchdb <= 0.4 stored `_local/` documents written through `bulk_docs`
/// (`put("_local/x")`) as ordinary documents; 0.5 keeps them in the local
/// store, where it looks them up. Each one moves there with its current
/// body; its revision tree, bodies and change entry are removed. Returns
/// the moves and the body keys they remove.
fn plan_local_moves(
    path: &Path,
    from: StoredFormat,
    docs: Option<&StrTable>,
    revs: Option<&StrTable>,
    changes: Option<&ReadOnlyTable<u64, &'static [u8]>>,
    locals: Option<&StrTable>,
    report: &mut UpgradeReport,
) -> Result<(Vec<LocalMove>, HashSet<String>)> {
    let mut moves = Vec::new();
    let mut moved_bodies = HashSet::new();
    let Some(docs) = docs else {
        return Ok((moves, moved_bodies));
    };
    // '0' follows '/': the range holds exactly the ids starting "_local/".
    for entry in db_err!(docs.range("_local/".."_local0"))? {
        let (key, value) = db_err!(entry)?;
        let id = key.value().to_string();
        let local_id = &id["_local/".len()..];
        let (tree, seq) = decode_doc_record(value.value())
            .map_err(|e| corrupt(path, format!("the record of document {:?}", id), e))?;
        let body_keys = match revs {
            Some(revs) => body_keys(revs, &id)?,
            None => Vec::new(),
        };

        let local = match winning_rev(&tree) {
            Some(winner) if !is_deleted(&tree) => {
                if local_id.is_empty() {
                    return Err(RouchError::DatabaseError(format!(
                        "cannot upgrade {}: it holds a document with the id \"_local/\", a \
                         local document with an empty name, which rouchdb 0.5 cannot read or \
                         write. Nothing was changed. Copy its contents if you need them, delete \
                         it with {}, then retry",
                        path.display(),
                        writer(from)
                    )));
                }
                if let Some(locals) = locals
                    && db_err!(locals.get(local_id))?.is_some()
                {
                    return Err(RouchError::DatabaseError(format!(
                        "cannot upgrade {}: the document {:?} and the local document {:?} \
                         (written with put_local) are distinct in {} but the same document in \
                         0.5. Nothing was changed. Remove one of them with {}, then retry",
                        path.display(),
                        id,
                        local_id,
                        match from {
                            StoredFormat::Legacy => "rouchdb 0.4",
                            _ => "the development build that wrote the file",
                        },
                        writer(from)
                    )));
                }
                let key = rev_data_key(&id, &winner.to_string());
                let stored: Option<RevDataRecord> = match revs {
                    Some(revs) => match db_err!(revs.get(key.as_str()))? {
                        Some(guard) => Some(decode_body(guard.value()).map_err(|e| {
                            corrupt(path, format!("the body of {:?} revision {}", id, winner), e)
                        })?),
                        None => None,
                    },
                    None => None,
                };
                // rouchdb 0.4 returned an empty body when none was stored.
                let (data, attachments) = match stored {
                    Some(rd) => (rd.data, rd.attachments.len() as u64),
                    None => (serde_json::Value::Object(Default::default()), 0),
                };
                let mut body = match data {
                    serde_json::Value::Object(map) => map,
                    _ => serde_json::Map::new(),
                };
                body.remove("_id");
                body.insert(
                    "_rev".into(),
                    serde_json::Value::String(format!("0-{}", winner.pos)),
                );
                let bytes = serde_json::to_vec(&serde_json::Value::Object(body))?;
                report.local_docs_moved += 1;
                report.local_attachments_dropped += attachments;
                report.local_conflicts_dropped += collect_conflicts(&tree).len() as u64;
                Some((local_id.to_string(), bytes))
            }
            _ => {
                report.local_tombstones_dropped += 1;
                None
            }
        };

        let owned_change = match changes {
            Some(changes) => match db_err!(changes.get(seq))? {
                Some(guard) => serde_json::from_slice::<ChangeRecord>(guard.value())
                    .is_ok_and(|change| change.doc_id == id),
                None => false,
            },
            None => false,
        };
        moved_bodies.extend(body_keys.iter().cloned());
        moves.push(LocalMove {
            id,
            local,
            body_keys,
            change_seq: owned_change.then_some(seq),
        });
    }
    Ok((moves, moved_bodies))
}

/// How rouchdb 0.4 ranked a spelling of a revision id in a document's tree:
/// greater is preferred (see [`UpgradeReport::case_duplicate_bodies_discarded`]).
/// `(is a leaf, is a live leaf, is in the tree, the id as stored)`.
type Rank = (bool, bool, bool, String);

/// `(is a leaf, is deleted)` of every node of `tree`, by revision id as
/// stored.
fn node_info(tree: &RevTree) -> HashMap<String, (bool, bool)> {
    let mut info = HashMap::new();
    traverse_rev_tree(tree, |pos, node, _| {
        info.insert(
            format!("{}-{}", pos, node.hash),
            (node.children.is_empty(), node.opts.deleted),
        );
    });
    info
}

fn rank(info: &HashMap<String, (bool, bool)>, rev: &str) -> Rank {
    match info.get(rev) {
        Some(&(leaf, deleted)) => (leaf, leaf && !deleted, true, rev.to_string()),
        None => (false, false, false, rev.to_string()),
    }
}

/// Stored bodies keyed by a revision id with upper-case digits get the
/// lower-case key. When several spellings of one revision have a body, the
/// best-ranked one is kept (see
/// [`UpgradeReport::case_duplicate_bodies_discarded`]) and the others are
/// dropped: reported if their body differs. Returns the moves, and the
/// merged revisions (as lower-case body keys).
fn plan_body_moves(
    path: &Path,
    docs: Option<&StrTable>,
    revs: Option<&StrTable>,
    moved_bodies: &HashSet<String>,
    report: &mut UpgradeReport,
) -> Result<(Vec<BodyMove>, HashSet<String>)> {
    let mut moves = Vec::new();
    let mut duplicates = HashSet::new();
    let Some(revs) = revs else {
        return Ok((moves, duplicates));
    };
    // Lower-case key -> the keys spelling it with upper case.
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in db_err!(revs.iter())? {
        let (key, _) = db_err!(entry)?;
        let key = key.value();
        if moved_bodies.contains(key) {
            continue;
        }
        // Revision strings hold no NUL: the last one ends the document id.
        if let Some((doc_id, rev)) = key.rsplit_once('\0')
            && let Cow::Owned(lower) = normalize_rev_str(rev)
        {
            groups
                .entry(rev_data_key(doc_id, &lower))
                .or_default()
                .push(key.to_string());
        }
    }

    for (to, mut spellings) in groups {
        if db_err!(revs.get(to.as_str()))?.is_some() {
            spellings.push(to.clone());
        }
        if spellings.len() == 1 {
            let keep = spellings.pop().expect("one spelling");
            moves.push(BodyMove {
                keep: keep.clone(),
                to,
                remove: vec![keep],
            });
            continue;
        }

        // The same revision under several spellings.
        duplicates.insert(to.clone());
        let (doc_id, _) = to.rsplit_once('\0').expect("a body key");
        let ranks = match docs {
            Some(docs) => match db_err!(docs.get(doc_id))? {
                Some(record) => {
                    let (tree, _) = decode_doc_record(record.value()).map_err(|e| {
                        corrupt(path, format!("the record of document {:?}", doc_id), e)
                    })?;
                    node_info(&tree)
                }
                None => HashMap::new(),
            },
            None => HashMap::new(),
        };
        let rev_of = |key: &str| key[doc_id.len() + 1..].to_string();
        let keep = spellings
            .iter()
            .max_by_key(|key| rank(&ranks, &rev_of(key)))
            .expect("spellings")
            .clone();
        let kept_bytes = db_err!(revs.get(keep.as_str()))?
            .map(|g| g.value().to_vec())
            .unwrap_or_default();
        for other in spellings.iter().filter(|k| **k != keep) {
            let bytes = db_err!(revs.get(other.as_str()))?
                .map(|g| g.value().to_vec())
                .unwrap_or_default();
            if !same_body(&bytes, &kept_bytes) {
                report
                    .case_duplicate_bodies_discarded
                    .push(DiscardedRevision {
                        doc_id: doc_id.to_string(),
                        rev: rev_of(other),
                        kept: rev_of(&keep),
                    });
            }
        }
        let remove = spellings.into_iter().filter(|k| *k != to).collect();
        moves.push(BodyMove { keep, to, remove });
    }
    Ok((moves, duplicates))
}

/// Whether two stored bodies hold the same revision (same bytes, or the
/// same JSON written differently).
fn same_body(a: &[u8], b: &[u8]) -> bool {
    if a == b {
        return true;
    }
    match (
        decode_body::<serde_json::Value>(a),
        decode_body::<serde_json::Value>(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The revision tree of document `id` with lower-case revision ids, or
/// `None` if it has no upper-case id. A revision present under several
/// spellings becomes one node (its merged revisions are added to
/// `duplicates`). Counts the normalized ids and a change of winner in
/// `report`.
fn normalize_doc_tree(
    tree: &RevTree,
    id: &str,
    duplicates: &mut HashSet<String>,
    report: &mut UpgradeReport,
) -> Option<RevTree> {
    let mut normalized = tree.clone();
    let changed = normalize_tree(&mut normalized);
    if changed == 0 {
        return None;
    }
    report.revs_normalized += changed;

    let mut spellings: HashMap<String, Vec<String>> = HashMap::new();
    traverse_rev_tree(tree, |pos, node, _| {
        spellings
            .entry(format!("{}-{}", pos, normalize_rev_hash(&node.hash)))
            .or_default()
            .push(format!("{}-{}", pos, node.hash));
    });
    let merged: Vec<(String, Vec<String>)> =
        spellings.into_iter().filter(|(_, s)| s.len() > 1).collect();
    if !merged.is_empty() {
        normalized = collapse(&normalized);
        // A merged revision is deleted if the spelling 0.4 ranked first was.
        let info = node_info(tree);
        let mut deleted = HashMap::new();
        for (rev, spelled) in &merged {
            duplicates.insert(rev_data_key(id, rev));
            let best = spelled
                .iter()
                .max_by_key(|s| rank(&info, s))
                .expect("spellings");
            deleted.insert(rev.clone(), info.get(best).is_some_and(|&(_, d)| d));
        }
        set_deleted(&mut normalized, &deleted);
    }

    let before = winning_rev(tree).map(|r| normalize_rev_str(&r.to_string()).into_owned());
    let after = winning_rev(&normalized).map(|r| r.to_string());
    if before != after {
        report.docs_with_changed_winner_count += 1;
        push_sample(&mut report.docs_with_changed_winner, id);
    }
    Some(normalized)
}

/// Lower-case the revision ids of `tree` (iteratively: histories can be
/// long). Returns how many changed.
fn normalize_tree(tree: &mut RevTree) -> u64 {
    let mut changed = 0;
    let mut stack: Vec<&mut RevNode> = tree.iter_mut().map(|p| &mut p.tree).collect();
    while let Some(node) = stack.pop() {
        if let Cow::Owned(lower) = normalize_rev_hash(&node.hash) {
            node.hash = lower;
            changed += 1;
        }
        stack.extend(node.children.iter_mut());
    }
    changed
}

/// Rebuild `tree`, in which some revisions appear more than once, by
/// merging its root-to-leaf paths: each revision becomes one node, with
/// the children of all its copies, available if any copy was.
fn collapse(tree: &RevTree) -> RevTree {
    let mut result: RevTree = Vec::new();
    for (pos, nodes) in root_to_leaf(tree) {
        let mut path: Option<RevNode> = None;
        for (hash, opts, status) in nodes.into_iter().rev() {
            path = Some(RevNode {
                hash,
                status,
                opts,
                children: path.into_iter().collect(),
            });
        }
        if let Some(node) = path {
            // A rev_limit of 0 stems nothing.
            result = merge_tree(&result, &RevPath { pos, tree: node }, 0).0;
        }
    }
    result
}

/// Set the deleted flag of the nodes named in `deleted` (`pos-hash`).
fn set_deleted(tree: &mut RevTree, deleted: &HashMap<String, bool>) {
    let mut stack: Vec<(&mut RevNode, u64)> =
        tree.iter_mut().map(|p| (&mut p.tree, p.pos)).collect();
    while let Some((node, pos)) = stack.pop() {
        if let Some(&flag) = deleted.get(&format!("{}-{}", pos, node.hash)) {
            node.opts.deleted = flag;
        }
        stack.extend(node.children.iter_mut().map(|c| (c, pos + 1)));
    }
}
