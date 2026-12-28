//! On-disk format management: recognizing which version wrote a file, the
//! format guard that keeps rouchdb 0.4 and earlier out of files they would
//! misread, the explicit upgrade of files written by rouchdb 0.5 or earlier,
//! and the verified backup taken before upgrading.
//!
//! # Why a guard
//!
//! rouchdb <= 0.4 opens a file by opening its six tables, `metadata` among
//! them, as `Table<&str, &[u8]>`. A 0.4 build reading a 0.5 file does not
//! fail cleanly: it cannot decode the flat document records written by 0.5,
//! treats those documents as missing and silently replaces their whole
//! history on the next write, and it cannot find any attachment. So a 0.5
//! file must be one that 0.4 refuses to open. redb checks the key and value
//! types of every table it opens, so the `metadata` table of a 0.5 file is a
//! guard table whose value type is named [`FORMAT_GUARD_TYPE_NAME`]: 0.4
//! (and 0.1 - 0.3) fail in `open` with
//! `metadata is of type Table<&str, rouchdb-format-2 (this file requires rouchdb >= 0.5)>`
//! before writing anything. The 0.5 metadata lives in `rouchdb_meta`.
//!
//! Every committed 0.5 file has the guard: it is written in the same
//! transaction that creates the file or upgrades it, and `destroy` keeps it.
//!
//! # How an upgrade runs
//!
//! rouchdb 0.5 and earlier used redb 2, whose files redb 4 refuses, so an
//! upgrade writes a new file:
//!
//! 1. The old file is opened with redb 2 in a way that cannot modify it (see
//!    `old_file`). Everything the upgrade will do is worked out from it: for
//!    a file of rouchdb 0.4 or earlier, the report and a plan of the writes
//!    (`analyze`). A file the upgrade would refuse is refused here, before
//!    any backup is written. A dry run stops here.
//! 2. The backup, if any, is written and verified (`back_up`).
//! 3. Every table is copied to a new file next to the old one, compared with
//!    the original, and the plan, if any, is applied to the copy
//!    (`write_new_file`).
//! 4. The new file, complete and durable, is renamed over the old one
//!    (`convert`). Until then the old file is as it was.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use redb::{MultimapTableHandle, ReadTransaction, TableError, TableHandle, WriteTransaction};

use super::analyze::{Plan, analyze};
use super::durable_file::Opened;
use super::old_file::OldFile;
use super::*;

/// The type name of the format guard's values.
///
/// NEVER CHANGE THIS STRING. Every file written by rouchdb 0.5 or later
/// stores it, and it is the text rouchdb 0.4 and earlier print when they
/// refuse such a file. Changing it would make every existing 0.5 file unreadable (redb
/// checks it on open). A future incompatible format must use a *new* guard
/// (for instance by changing the guard table's type again), never edit this
/// one.
pub(crate) const FORMAT_GUARD_TYPE_NAME: &str =
    "rouchdb-format-2 (this file requires rouchdb >= 0.5)";

/// Zero-sized value type of the format guard table. Only its type name
/// matters (see [`FORMAT_GUARD_TYPE_NAME`]).
#[derive(Debug)]
pub(crate) struct FormatGuard;

macro_rules! impl_format_guard {
    ($redb:ident) => {
        impl $redb::Value for FormatGuard {
            type SelfType<'a>
                = FormatGuard
            where
                Self: 'a;
            type AsBytes<'a>
                = [u8; 0]
            where
                Self: 'a;

            fn fixed_width() -> Option<usize> {
                Some(0)
            }

            fn from_bytes<'a>(_data: &'a [u8]) -> FormatGuard
            where
                Self: 'a,
            {
                FormatGuard
            }

            fn as_bytes<'a, 'b: 'a>(_value: &'a FormatGuard) -> [u8; 0]
            where
                Self: 'b,
            {
                []
            }

            fn type_name() -> $redb::TypeName {
                $redb::TypeName::new(FORMAT_GUARD_TYPE_NAME)
            }
        }
    };
}
impl_format_guard!(redb);
impl_format_guard!(redb2);

/// The format guard: the `metadata` table of a 0.5 file (see the module
/// documentation). NEVER CHANGE its name or types.
pub(crate) const GUARD_TABLE: TableDefinition<&str, FormatGuard> = TableDefinition::new("metadata");
const GUARD_KEY: &str = "format";

/// The metadata table of files written by rouchdb <= 0.4 and by unreleased
/// 0.5 development builds. Same name as [`GUARD_TABLE`], other value type.
pub(crate) const LEGACY_META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");

/// Tables of a current file, the guard included.
const CURRENT_TABLES: [&str; 7] = [
    "docs",
    "rev_data",
    "changes",
    "local_docs",
    "attachments",
    "rouchdb_meta",
    "metadata",
];

/// How many document ids an [`UpgradeReport`] lists per category.
pub const REPORT_SAMPLE: usize = 50;

/// redb's page cache for the databases the upgrade and the backup open.
/// redb's default (1 GiB) would let the upgrade of a large file hold about
/// that much memory: every attachment is read once to be re-keyed and once
/// to be copied to the backup. The upgrade reads each record once or twice,
/// so a large cache buys nothing.
const UPGRADE_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// What the name of the file an upgrade is writing ends with.
const NEW_FILE_SUFFIX: &str = ".rouchdb-upgrading";

// ---------------------------------------------------------------------------
// Public API types
// ---------------------------------------------------------------------------

/// What to do when a file written by an older rouchdb is opened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpgradePolicy {
    /// Refuse files written by rouchdb 0.5 or earlier with
    /// [`RouchError::UpgradeRequired`], without modifying them (the
    /// default).
    #[default]
    Refuse,
    /// Upgrade after writing a verified backup, an exact copy of the file
    /// that the version which wrote it can still open: to the given path, or
    /// next to the file, to `<file>.rouchdb-0.5.bak`, or
    /// `<file>.rouchdb-0.4.bak` for a file written by rouchdb 0.4 or earlier
    /// (`<file>.rouchdb-0.5-pre.bak` for an unreleased 0.5 development
    /// build). The upgrade is refused if the backup path already exists.
    WithBackup(Option<PathBuf>),
    /// Upgrade without a backup. The upgrade itself is atomic (the file is
    /// replaced completely or not at all), but afterwards older versions of
    /// rouchdb can no longer open the file, and there is no way back.
    InPlaceNoBackup,
}

/// Options of [`RedbAdapter::open_with`](crate::RedbAdapter::open_with).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenOptions {
    /// How files written by an older rouchdb are handled.
    pub upgrade: UpgradePolicy,
}

impl OpenOptions {
    /// The defaults: files written by rouchdb 0.5 or earlier are refused.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the [`UpgradePolicy`].
    pub fn upgrade(mut self, policy: UpgradePolicy) -> Self {
        self.upgrade = policy;
        self
    }
}

/// The on-disk format a file was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoredFormat {
    /// Written by rouchdb 0.1 - 0.4.
    Legacy,
    /// Written by an unreleased 0.5 development build (on-disk `schema` 1 or
    /// 2 without the format guard).
    PreRelease {
        /// The schema number recorded in the file.
        schema: u32,
    },
    /// Written by rouchdb 0.5: the tables of the current format, in a file
    /// of redb 2.
    V05,
    /// Already in the current format.
    Current,
}

/// A stored revision body the upgrade discarded: the file held the same
/// revision under two spellings of its id that differ only in case (see
/// [`UpgradeReport::case_duplicate_bodies_discarded`]), with different
/// bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiscardedRevision {
    /// The document.
    pub doc_id: String,
    /// The revision id as it was stored, whose body was discarded.
    pub rev: String,
    /// The revision id as it was stored, whose body was kept (under its
    /// lower-case id).
    pub kept: String,
}

/// What an upgrade found and did. Counts describe the file after the
/// upgrade; each `docs_with_…` list holds at most [`REPORT_SAMPLE`] ids (the
/// matching `…_count` has the total).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpgradeReport {
    /// The upgraded file.
    pub path: PathBuf,
    /// The format the file was in.
    pub from: StoredFormat,
    /// Whether changes were committed (`false` for a dry run
    /// ([`RedbAdapter::inspect_upgrade`](crate::RedbAdapter::inspect_upgrade))
    /// and for a file that already was current).
    pub upgraded: bool,
    /// Where the backup was written, if one was.
    pub backup: Option<PathBuf>,
    /// Size of the file before the upgrade, in bytes. How much free disk
    /// space the upgrade needs depends on it: see the [`fmt::Display`] output.
    pub file_size: u64,
    /// Live documents.
    pub doc_count: u64,
    /// Deleted documents.
    pub doc_del_count: u64,
    /// Attachment byte entries re-keyed from `doc_id\0name` to their digest.
    pub attachments_rekeyed: u64,
    /// Attachment references (in any stored revision) whose bytes are not in
    /// the file. rouchdb <= 0.4 stored one copy of the bytes per document
    /// and attachment name, so re-attaching a name overwrote the bytes older
    /// revisions pointed at: these were already lost before the upgrade.
    pub missing_attachment_refs: u64,
    /// Documents with at least one such missing attachment (sample).
    pub docs_with_missing_attachments: Vec<String>,
    /// `_local/` documents that rouchdb <= 0.4 stored as ordinary documents
    /// and that were moved to the local document store (where 0.5 reads
    /// them). Their current body is kept, with revision `0-N` where `N` is
    /// the generation of their last revision.
    pub local_docs_moved: u64,
    /// `_local/` documents whose last revision was a deletion: removed.
    pub local_tombstones_dropped: u64,
    /// Conflicting (losing) revisions of moved `_local/` documents: dropped,
    /// as local documents have no revision tree.
    pub local_conflicts_dropped: u64,
    /// Attachments of moved `_local/` documents: dropped, as local documents
    /// have none (their bytes stay until the next compaction).
    pub local_attachments_dropped: u64,
    /// Revision ids written in upper-case hexadecimal (accepted by
    /// rouchdb <= 0.4 in replicated writes) and rewritten in lower case,
    /// which is how 0.5 looks revisions up.
    pub revs_normalized: u64,
    /// Revisions the file held under more than one spelling of their id
    /// (differing only in case, such as `2-ABC…` and `2-abc…`), which 0.5
    /// treats as one revision: each was merged into one lower-case revision.
    /// When both spellings had a stored body, the bodies were compared: an
    /// identical copy was dropped, a different one is listed in
    /// [`case_duplicate_bodies_discarded`](Self::case_duplicate_bodies_discarded).
    pub case_duplicate_revs_merged: u64,
    /// Bodies of case-duplicate revisions that differed from the body kept,
    /// and were discarded (all of them, not a sample; they remain in the
    /// backup). The body kept is that of the spelling rouchdb 0.4 ranked
    /// first: a leaf before an inner revision, a live leaf before a deleted
    /// one, then the greater id in byte order (lower case sorts after upper
    /// case), which is the order in which 0.4 picked the winning revision.
    /// So if one spelling was the document's winning revision in 0.4, its
    /// body is the one kept.
    pub case_duplicate_bodies_discarded: Vec<DiscardedRevision>,
    /// Documents whose winning revision is a different revision after the
    /// upgrade (sample). Revision ids are compared by lower case: 0.4
    /// compared upper-case ids as written (`B` sorts before `a`), 0.5
    /// compares the lower-case ids, so the winner among conflicting
    /// revisions can change.
    pub docs_with_changed_winner: Vec<String>,
    /// Total number of such documents.
    pub docs_with_changed_winner_count: u64,
    /// Stored bodies of non-leaf (old) revisions. The first
    /// [`compact`](rouchdb_core::adapter::Adapter::compact) after the upgrade
    /// deletes them (rouchdb <= 0.4's `compact` did nothing).
    pub old_revision_bodies: u64,
    /// Documents with attachment bytes that only old revisions reference
    /// (sample): the first compaction deletes those bytes. rouchdb <= 0.4
    /// dropped the attachments of a document whose body was updated without
    /// them, so they are often only reachable from an older revision.
    pub docs_with_old_only_attachments: Vec<String>,
    /// Total number of such documents.
    pub docs_with_old_only_attachments_count: u64,
    /// Total number of documents with missing attachment bytes.
    pub docs_with_missing_attachments_count: u64,
    /// Problems that did not stop the upgrade (for instance, the directory
    /// holding the backup could not be synced after the backup was renamed).
    pub warnings: Vec<String>,
}

impl UpgradeReport {
    pub(crate) fn new(path: &Path, from: StoredFormat) -> Self {
        UpgradeReport {
            path: path.to_path_buf(),
            from,
            upgraded: false,
            backup: None,
            file_size: fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            doc_count: 0,
            doc_del_count: 0,
            attachments_rekeyed: 0,
            missing_attachment_refs: 0,
            docs_with_missing_attachments: Vec::new(),
            local_docs_moved: 0,
            local_tombstones_dropped: 0,
            local_conflicts_dropped: 0,
            local_attachments_dropped: 0,
            revs_normalized: 0,
            case_duplicate_revs_merged: 0,
            case_duplicate_bodies_discarded: Vec::new(),
            docs_with_changed_winner: Vec::new(),
            docs_with_changed_winner_count: 0,
            old_revision_bodies: 0,
            docs_with_old_only_attachments: Vec::new(),
            docs_with_old_only_attachments_count: 0,
            docs_with_missing_attachments_count: 0,
            warnings: Vec::new(),
        }
    }
}

/// `bytes` for people: `270.0 MB`.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} bytes", bytes)
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

impl fmt::Display for UpgradeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let from = match self.from {
            StoredFormat::Legacy => "rouchdb 0.4 or earlier".to_string(),
            StoredFormat::PreRelease { schema } => {
                format!("a 0.5 development build (schema {})", schema)
            }
            StoredFormat::V05 => "rouchdb 0.5".to_string(),
            StoredFormat::Current => "the current format".to_string(),
        };
        writeln!(f, "file: {}", self.path.display())?;
        writeln!(f, "written by: {}", from)?;
        let state = match (self.from, self.upgraded) {
            (StoredFormat::Current, _) => "already current, nothing to do",
            (_, true) => "upgraded",
            (_, false) => "not modified (dry run: the file was only read)",
        };
        writeln!(f, "status: {}", state)?;
        if let Some(backup) = &self.backup {
            writeln!(f, "backup: {}", backup.display())?;
        }
        write!(
            f,
            "documents: {} live, {} deleted",
            self.doc_count, self.doc_del_count
        )?;
        if self.from == StoredFormat::Current {
            return Ok(());
        }
        if self.from == StoredFormat::V05 {
            // The rest counts what changes in older files.
            for warning in &self.warnings {
                write!(f, "\nwarning: {}", warning)?;
            }
            return self.write_notes(f);
        }
        writeln!(f)?;
        writeln!(
            f,
            "attachment byte entries re-keyed by digest: {}",
            self.attachments_rekeyed
        )?;
        writeln!(
            f,
            "_local/ documents moved to the local store: {} (tombstones dropped: {}, \
             conflicting revisions dropped: {}, attachments dropped: {})",
            self.local_docs_moved,
            self.local_tombstones_dropped,
            self.local_conflicts_dropped,
            self.local_attachments_dropped
        )?;
        writeln!(
            f,
            "upper-case revision ids normalized: {}",
            self.revs_normalized
        )?;
        writeln!(
            f,
            "revisions stored under two spellings differing only in case, merged: {}",
            self.case_duplicate_revs_merged
        )?;
        writeln!(
            f,
            "differing bodies of such revisions discarded (kept in the backup): {}",
            self.case_duplicate_bodies_discarded.len()
        )?;
        for d in &self.case_duplicate_bodies_discarded {
            writeln!(
                f,
                "  document {:?}: discarded the body of {}, kept the body of {}",
                d.doc_id, d.rev, d.kept
            )?;
        }
        writeln!(
            f,
            "documents whose winning revision changes (0.5 compares revision ids in lower \
             case): {}{}",
            self.docs_with_changed_winner_count,
            sample_suffix(&self.docs_with_changed_winner)
        )?;
        writeln!(
            f,
            "attachment references whose bytes were already missing: {} (in {} documents{})",
            self.missing_attachment_refs,
            self.docs_with_missing_attachments_count,
            sample_suffix(&self.docs_with_missing_attachments)
        )?;
        writeln!(
            f,
            "old revision bodies the first compact() will delete: {}",
            self.old_revision_bodies
        )?;
        write!(
            f,
            "documents with attachment bytes only old revisions reference \
             (deleted by the first compact()): {}{}",
            self.docs_with_old_only_attachments_count,
            sample_suffix(&self.docs_with_old_only_attachments)
        )?;
        for warning in &self.warnings {
            write!(f, "\nwarning: {}", warning)?;
        }
        self.write_notes(f)
    }
}

impl UpgradeReport {
    /// The advice after the facts, which depends on whether this was a dry
    /// run, on the backup and on who wrote the file.
    fn write_notes(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.from == StoredFormat::V05 {
            return self.write_notes_v05(f);
        }
        let legacy = self.from == StoredFormat::Legacy;
        writeln!(f)?;
        if !self.upgraded {
            writeln!(f)?;
            writeln!(
                f,
                "Disk space: the upgrade needs about twice the file size free (about {}): \
                 it writes a new file, which replaces the old one. The backup, written by \
                 default, needs about the file size again: about three times the file \
                 size (about {}) free when backing up.",
                human_size(self.file_size.saturating_mul(2)),
                human_size(self.file_size.saturating_mul(3))
            )?;
            write!(
                f,
                "Backup: unless told otherwise the upgrade first writes a verified backup to {}",
                default_backup_path(&self.path, self.from).display()
            )?;
            if legacy {
                writeln!(
                    f,
                    ", which rouchdb 0.4 can still open. After the upgrade rouchdb 0.4 can no \
                     longer open this file."
                )?;
            } else {
                writeln!(
                    f,
                    " (a copy of the file as the development build left it; rouchdb 0.4 cannot \
                     open it)."
                )?;
            }
            write!(
                f,
                "WARNING: rouchdb 0.4 never compacted. The first compact() after the upgrade \
                 will permanently delete the old revision bodies and the attachment bytes \
                 counted above."
            )
        } else {
            writeln!(f)?;
            write!(
                f,
                "WARNING: rouchdb 0.4 never compacted. The first compact() after this upgrade \
                 permanently deletes the old revision bodies and the attachment bytes counted \
                 above. "
            )?;
            match (&self.backup, legacy) {
                (Some(backup), true) => write!(
                    f,
                    "Keep the backup ({}) until you have checked that you do not need them: it \
                     is a complete copy of the file as rouchdb 0.4 left it, and still opens in \
                     rouchdb 0.4. This file no longer does.",
                    backup.display()
                ),
                (Some(backup), false) => write!(
                    f,
                    "Keep the backup ({}) until you have checked that you do not need them: it \
                     is a copy of the file as the 0.5 development build left it (rouchdb 0.4 \
                     cannot open it; this version upgrades it again).",
                    backup.display()
                ),
                (None, true) => write!(
                    f,
                    "No backup was written: make sure you have another copy before compacting \
                     if you may need them. rouchdb 0.4 can no longer open this file."
                ),
                (None, false) => write!(
                    f,
                    "No backup was written: make sure you have another copy before compacting \
                     if you may need them."
                ),
            }
        }
    }
}

impl UpgradeReport {
    /// [`write_notes`](Self::write_notes) for a file written by rouchdb 0.5,
    /// whose contents do not change.
    fn write_notes_v05(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f)?;
        writeln!(f)?;
        if !self.upgraded {
            return write!(
                f,
                "Disk space: the upgrade writes a new file, which replaces the old one, and \
                 needs about the file size free (about {}). The backup, written by default, \
                 needs as much again.\n\
                 Backup: unless told otherwise the upgrade first writes a verified backup to \
                 {}, which rouchdb 0.5 can still open.\n\
                 WARNING: after the upgrade rouchdb 0.5 and earlier can no longer open this \
                 file.",
                human_size(self.file_size),
                default_backup_path(&self.path, self.from).display()
            );
        }
        write!(
            f,
            "WARNING: rouchdb 0.5 and earlier can no longer open this file. "
        )?;
        match &self.backup {
            Some(backup) => write!(
                f,
                "The backup ({}) is an exact copy of the file as it was, and still opens in \
                 rouchdb 0.5: keep it until you are sure that you will not go back.",
                backup.display()
            ),
            None => write!(f, "No backup was written."),
        }
    }
}

fn sample_suffix(ids: &[String]) -> String {
    if ids.is_empty() {
        String::new()
    } else {
        format!(": {:?}", ids)
    }
}

pub(crate) fn push_sample(sample: &mut Vec<String>, id: &str) {
    if sample.len() < REPORT_SAMPLE {
        sample.push(id.to_string());
    }
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

enum Detected {
    /// No tables: a new file.
    Empty,
    /// A current file. `missing_tables` if some table must be created.
    Current {
        meta: MetaRecord,
        missing_tables: bool,
    },
}

fn newer_error(path: &Path, schema: u32) -> RouchError {
    RouchError::DatabaseError(format!(
        "{}: on-disk schema version {} is newer than the {} this version of rouchdb \
         supports; open it with a newer rouchdb (the file was not modified)",
        path.display(),
        schema,
        SCHEMA_VERSION
    ))
}

fn unknown_format(path: &Path, e: impl fmt::Display) -> RouchError {
    RouchError::DatabaseError(format!(
        "{}: written in an on-disk format this version of rouchdb does not know \
         ({}); open it with a newer rouchdb (the file was not modified)",
        path.display(),
        e
    ))
}

fn not_rouchdb(path: &Path, tables: &[String]) -> RouchError {
    RouchError::DatabaseError(format!(
        "{}: not a rouchdb database (tables: {}); the file was not modified",
        path.display(),
        tables.join(", ")
    ))
}

/// Decode the metadata record of a file and check its schema.
fn check_meta(path: &Path, bytes: Option<&[u8]>) -> Result<MetaRecord> {
    let bytes = bytes.ok_or_else(|| {
        RouchError::DatabaseError(format!(
            "{}: not a rouchdb database (its metadata table has no metadata record); the \
             file was not modified",
            path.display()
        ))
    })?;
    let meta: MetaRecord = serde_json::from_slice(bytes).map_err(|e| {
        RouchError::DatabaseError(format!(
            "{}: the metadata record cannot be decoded ({}); the file was not modified",
            path.display(),
            e
        ))
    })?;
    if meta.schema > SCHEMA_VERSION {
        return Err(newer_error(path, meta.schema));
    }
    Ok(meta)
}

fn unreadable_meta(path: &Path, e: impl fmt::Display) -> RouchError {
    RouchError::DatabaseError(format!(
        "{}: the rouchdb metadata is missing or unreadable ({}); the file was not modified",
        path.display(),
        e
    ))
}

fn detect(db: &Database, path: &Path) -> Result<Detected> {
    let txn = db_err!(db.begin_read())?;
    let mut names: Vec<String> = db_err!(txn.list_tables())?
        .map(|t| t.name().to_string())
        .collect();
    names.extend(db_err!(txn.list_multimap_tables())?.map(|t| t.name().to_string()));
    if names.is_empty() {
        return Ok(Detected::Empty);
    }
    match txn.open_table(GUARD_TABLE) {
        Ok(_) => {
            let table = txn
                .open_table(META_TABLE)
                .map_err(|e| unreadable_meta(path, e))?;
            let record = db_err!(table.get(META_KEY))?;
            let meta = check_meta(path, record.as_ref().map(|g| g.value()))?;
            let missing_tables = CURRENT_TABLES.iter().any(|t| !names.iter().any(|n| n == t));
            Ok(Detected::Current {
                meta,
                missing_tables,
            })
        }
        // A file written by a later format, whose guard type name says which
        // version it needs.
        Err(e @ TableError::TableTypeMismatch { .. }) => Err(unknown_format(path, e)),
        Err(TableError::TableDoesNotExist(_)) => Err(not_rouchdb(path, &names)),
        Err(e) => Err(RouchError::DatabaseError(e.to_string())),
    }
}

/// The format of a file written with redb 2, its metadata record, and the
/// tables to copy: every one but the guard.
fn detect_old(
    db: &redb2::Database,
    path: &Path,
) -> Result<(StoredFormat, MetaRecord, Vec<&'static str>)> {
    use redb2::{MultimapTableHandle as _, TableHandle as _};
    const GUARD: redb2::TableDefinition<&str, FormatGuard> =
        redb2::TableDefinition::new("metadata");

    let txn = db_err!(db.begin_read())?;
    let mut names: Vec<String> = db_err!(txn.list_tables())?
        .map(|t| t.name().to_string())
        .collect();
    let multimaps: Vec<String> = db_err!(txn.list_multimap_tables())?
        .map(|t| t.name().to_string())
        .collect();
    if names.is_empty() && multimaps.is_empty() {
        return Err(RouchError::DatabaseError(format!(
            "{}: the file holds no database",
            path.display()
        )));
    }

    let guarded = match txn.open_table(GUARD) {
        Ok(_) => true,
        Err(redb2::TableError::TableTypeMismatch { .. }) => false,
        Err(redb2::TableError::TableDoesNotExist(_)) => {
            names.extend(multimaps);
            return Err(not_rouchdb(path, &names));
        }
        Err(e) => return Err(RouchError::DatabaseError(e.to_string())),
    };
    let meta_table = if guarded { "rouchdb_meta" } else { "metadata" };
    let table = txn
        .open_table(redb2::TableDefinition::<&str, &[u8]>::new(meta_table))
        .map_err(|e| {
            if guarded {
                unreadable_meta(path, e)
            } else {
                unknown_format(path, e)
            }
        })?;
    let record = db_err!(redb2::ReadableTable::get(&table, META_KEY))?;
    let meta = check_meta(path, record.as_ref().map(|g| g.value()))?;

    let from = match meta.schema {
        _ if guarded => StoredFormat::V05,
        0 => StoredFormat::Legacy,
        schema => StoredFormat::PreRelease { schema },
    };
    let mut tables = Vec::new();
    for name in names.iter().chain(&multimaps) {
        if guarded && name == "metadata" {
            continue;
        }
        match CURRENT_TABLES.iter().find(|known| *known == name) {
            Some(known) if !multimaps.contains(name) => tables.push(*known),
            _ => {
                return Err(RouchError::DatabaseError(format!(
                    "cannot upgrade {}: it holds a table rouchdb did not create ({:?}). \
                     Nothing was changed. Remove that table with the program that created \
                     it, then retry",
                    path.display(),
                    name
                )));
            }
        }
    }
    Ok((from, meta, tables))
}

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

/// Create every table of the current format (the guard included) that does
/// not exist yet.
fn create_current_tables(txn: &WriteTransaction) -> Result<()> {
    create_tables(txn)?;
    let mut guard = db_err!(txn.open_table(GUARD_TABLE))?;
    db_err!(guard.insert(GUARD_KEY, FormatGuard))?;
    Ok(())
}

fn create_missing_tables(db: &Database) -> Result<()> {
    let txn = db_err!(db.begin_write())?;
    create_current_tables(&txn)?;
    db_err!(txn.commit())
}

/// Open (or create) the file at `path` as `open_with` does.
pub(crate) fn open_database(
    path: &Path,
    options: &OpenOptions,
) -> Result<(Database, Option<UpgradeReport>)> {
    let mut report = None;
    let db = match durable_file::create(&redb::Builder::new(), path)? {
        Opened::Database(db) => db,
        Opened::OldFileFormat => {
            if options.upgrade == UpgradePolicy::Refuse {
                return Err(RouchError::UpgradeRequired {
                    path: path.to_path_buf(),
                });
            }
            report = Some(upgrade_file(path, &options.upgrade, false)?);
            match durable_file::open(&redb::Builder::new(), path)? {
                Opened::Database(db) => db,
                Opened::OldFileFormat => {
                    return Err(RouchError::DatabaseError(format!(
                        "{}: another program replaced the file after its upgrade",
                        path.display()
                    )));
                }
            }
        }
    };
    match detect(&db, path)? {
        Detected::Empty => {
            // The tables, the metadata and the guard are created together:
            // no committed state of the file lacks the guard.
            let txn = db_err!(db.begin_write())?;
            create_current_tables(&txn)?;
            write_meta(
                &mut db_err!(txn.open_table(META_TABLE))?,
                &MetaRecord::new(),
            )?;
            db_err!(txn.commit())?;
            // Make the name of the new file durable too. As in SQLite, not
            // an error: some file systems cannot sync a directory.
            let _ = fault::hit("create:sync_dir")
                .map_err(|e| std::io::Error::other(e.to_string()))
                .and_then(|()| sync_parent_dir(path));
        }
        // Opening a current file writes nothing unless a table is missing.
        Detected::Current { missing_tables, .. } => {
            if missing_tables {
                create_missing_tables(&db)?;
            }
        }
    }
    Ok((db, report))
}

/// [`RedbAdapter::upgrade`](crate::RedbAdapter::upgrade) and
/// [`RedbAdapter::inspect_upgrade`](crate::RedbAdapter::inspect_upgrade)
/// (`dry_run`).
pub(crate) fn upgrade_file(
    path: &Path,
    policy: &UpgradePolicy,
    dry_run: bool,
) -> Result<UpgradeReport> {
    if !dry_run && *policy == UpgradePolicy::Refuse {
        return Err(RouchError::BadRequest(
            "UpgradePolicy::Refuse does not upgrade: use WithBackup or InPlaceNoBackup \
             (or inspect_upgrade for a dry run)"
                .into(),
        ));
    }
    if !path.exists() {
        return Err(RouchError::NotFound(format!(
            "database file {} does not exist",
            path.display()
        )));
    }
    let db = match durable_file::open(
        redb::Builder::new().set_cache_size(UPGRADE_CACHE_BYTES),
        path,
    )? {
        Opened::Database(db) => db,
        Opened::OldFileFormat => return run_upgrade(path, policy, dry_run),
    };
    match detect(&db, path)? {
        Detected::Empty => Err(RouchError::DatabaseError(format!(
            "{}: the file holds no database",
            path.display()
        ))),
        Detected::Current {
            meta,
            missing_tables,
        } => {
            if missing_tables && !dry_run {
                create_missing_tables(&db)?;
            }
            let mut report = UpgradeReport::new(path, StoredFormat::Current);
            report.doc_count = meta.doc_count;
            report.doc_del_count = meta.doc_del_count;
            Ok(report)
        }
    }
}

/// Default backup location: `<file>.rouchdb-0.5.bak`, or
/// `<file>.rouchdb-0.4.bak`, or `<file>.rouchdb-0.5-pre.bak` for a
/// development-build file.
pub(crate) fn default_backup_path(path: &Path, from: StoredFormat) -> PathBuf {
    with_suffix(
        path,
        match from {
            StoredFormat::Legacy => ".rouchdb-0.4.bak",
            StoredFormat::PreRelease { .. } => ".rouchdb-0.5-pre.bak",
            StoredFormat::V05 | StoredFormat::Current => ".rouchdb-0.5.bak",
        },
    )
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn run_upgrade(path: &Path, policy: &UpgradePolicy, dry_run: bool) -> Result<UpgradeReport> {
    let old = OldFile::open(path, UPGRADE_CACHE_BYTES)?;

    // Read only: a refusal happens here, before any backup, and a dry run
    // ends here without writing anything.
    let (from, meta, tables) = detect_old(&old.db, path)?;
    let (mut report, plan) = if from == StoredFormat::V05 {
        let mut report = UpgradeReport::new(path, from);
        report.doc_count = meta.doc_count;
        report.doc_del_count = meta.doc_del_count;
        (report, None)
    } else {
        let mut report = UpgradeReport::new(path, from);
        let plan = analyze(&old.db, path, meta.schema, from, &mut report)?;
        (report, Some(plan))
    };
    if dry_run {
        return Ok(report);
    }

    if let UpgradePolicy::WithBackup(dest) = policy {
        let dest = dest
            .clone()
            .unwrap_or_else(|| default_backup_path(path, from));
        report.warnings.extend(back_up(&old, path, &dest)?);
        report.backup = Some(dest);
    }
    match convert(old, path, &tables, plan.as_ref()) {
        Ok(warning) => report.warnings.extend(warning),
        Err(e) => {
            // The file is exactly as it was, so the backup is redundant (and
            // would block a retry).
            if let Some(dest) = &report.backup {
                let _ = fs::remove_file(dest);
            }
            return Err(RouchError::DatabaseError(format!(
                "upgrading {} failed: {} (the file was not changed)",
                path.display(),
                e
            )));
        }
    }
    report.upgraded = true;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

/// Write the current form of `old`, the file at `path`, to a new file next
/// to it, and put it in its place. The old file is only read, and the new one
/// is complete and durable before it gets the name: a crash at any point
/// leaves one or the other. Returns a warning if the directory could not be
/// synced after the rename.
fn convert(
    old: OldFile,
    path: &Path,
    tables: &[&'static str],
    plan: Option<&Plan>,
) -> Result<Option<String>> {
    // If `path` is a symbolic link, replace the file it points to.
    let path = &fs::canonicalize(path)?;
    let new = &with_suffix(path, NEW_FILE_SUFFIX);
    let result = write_new_file(&old, path, new, tables, plan).and_then(|()| {
        fault::hit("upgrade:before_rename")?;
        // Keep the old file locked until it has lost its name, so that no
        // other process opens it meanwhile.
        let renamed = fs::rename(new, path);
        drop(old);
        // Some file systems of Windows do not replace an open file.
        #[cfg(windows)]
        let renamed = renamed.or_else(|_| fs::rename(new, path));
        Ok(renamed?)
    });
    if let Err(e) = result {
        let _ = fs::remove_file(new);
        return Err(e);
    }
    let synced = fault::hit("upgrade:sync_dir")
        .map_err(|e| std::io::Error::other(e.to_string()))
        .and_then(|()| sync_parent_dir(path));
    Ok(synced.err().map(|e| {
        format!(
            "the file was upgraded, but its directory could not be synced after the rename \
             ({e}): if the machine crashes soon, the old file may reappear in its place"
        )
    }))
}

fn write_new_file(
    old: &OldFile,
    path: &Path,
    new: &Path,
    tables: &[&'static str],
    plan: Option<&Plan>,
) -> Result<()> {
    // Left by an upgrade that was interrupted. No other one is running: it
    // would have the old file locked.
    match fs::remove_file(new) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(new)?;
    // Before it holds any data: the old file may be private.
    copy_ownership(path, &file)?;
    drop(file);

    let source = db_err!(old.db.begin_read())?;
    let db = open_new(new)?;
    let txn = db_err!(db.begin_write())?;
    for name in tables {
        copy_table(&source, &txn, name)?;
    }
    db_err!(txn.commit())?;
    drop(db);

    fault::hit("upgrade:verify")?;
    let db = open_new(new)?;
    let copy = db_err!(db.begin_read())?;
    for name in tables {
        verify_table(&source, &copy, name)?;
    }
    drop(copy);

    let txn = db_err!(db.begin_write())?;
    match plan {
        Some(plan) => apply(&txn, plan)?,
        None => create_current_tables(&txn)?,
    }
    fault::hit("upgrade:before_commit")?;
    db_err!(txn.commit())?;
    drop(db);

    // redb's commits are durable; this covers what it writes on closing, and
    // the owner and permissions.
    durable_file::sync_all(new)?;
    Ok(())
}

fn open_new(path: &Path) -> Result<Database> {
    match durable_file::create(
        redb::Builder::new().set_cache_size(UPGRADE_CACHE_BYTES),
        path,
    )? {
        Opened::Database(db) => Ok(db),
        Opened::OldFileFormat => Err(RouchError::DatabaseError(format!(
            "{}: another program changed the file",
            path.display()
        ))),
    }
}

/// Give `file` the permissions of the file at `path` and, if possible, its
/// owner and group: only root can give a file away.
fn copy_ownership(path: &Path, file: &fs::File) -> std::io::Result<()> {
    let metadata = fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
        let (uid, gid) = (metadata.uid(), metadata.gid());
        let grouped = fchown(file, Some(uid), Some(gid)).is_ok()
            || fchown(file, None, Some(gid)).is_ok()
            || file.metadata()?.gid() == gid;
        // What the old group could do is not for another group.
        let mask = if grouped { 0o7777 } else { 0o7707 };
        file.set_permissions(fs::Permissions::from_mode(metadata.mode() & mask))
    }
    #[cfg(not(unix))]
    file.set_permissions(metadata.permissions())
}

/// Run `$body` with the types of the keys of table `$name` in redb 2 and in
/// redb 4. The values of every table but the guard are bytes.
macro_rules! with_table {
    ($name:expr, |$old:ident, $new:ident, $key:ident| $body:block) => {
        if $name == "changes" {
            type $key = u64;
            let $old = redb2::TableDefinition::<u64, &[u8]>::new($name);
            let $new = TableDefinition::<u64, &[u8]>::new($name);
            $body
        } else {
            type $key = &'static str;
            let $old = redb2::TableDefinition::<&str, &[u8]>::new($name);
            let $new = TableDefinition::<&str, &[u8]>::new($name);
            $body
        }
    };
}

fn copy_table(source: &redb2::ReadTransaction, dest: &WriteTransaction, name: &str) -> Result<()> {
    with_table!(name, |old, new, K| {
        let from = db_err!(source.open_table(old))?;
        let mut to = db_err!(dest.open_table(new))?;
        for entry in db_err!(redb2::ReadableTable::iter(&from))? {
            let (key, value) = db_err!(entry)?;
            let key: <K as redb::Value>::SelfType<'_> = key.value();
            db_err!(to.insert(key, value.value()))?;
        }
        Ok(())
    })
}

/// Compare two tables entry by entry.
fn verify_table(source: &redb2::ReadTransaction, copy: &ReadTransaction, name: &str) -> Result<()> {
    let mismatch = || {
        RouchError::DatabaseError(format!(
            "verification failed: table {name} differs from the original"
        ))
    };
    with_table!(name, |old, new, K| {
        let a = db_err!(source.open_table(old))?;
        let b = db_err!(copy.open_table(new))?;
        let mut left = db_err!(redb2::ReadableTable::iter(&a))?;
        let mut right = db_err!(b.iter())?;
        loop {
            match (left.next(), right.next()) {
                (None, None) => return Ok(()),
                (Some(x), Some(y)) => {
                    let (xk, xv) = db_err!(x)?;
                    let (yk, yv) = db_err!(y)?;
                    let key: <K as redb::Value>::SelfType<'_> = xk.value();
                    if key != yk.value() || xv.value() != yv.value() {
                        return Err(mismatch());
                    }
                }
                _ => return Err(mismatch()),
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Applying the plan (one write transaction)
// ---------------------------------------------------------------------------

fn apply(txn: &WriteTransaction, plan: &Plan) -> Result<()> {
    create_tables(txn)?;
    {
        // One attachment in memory at a time.
        let mut atts = db_err!(txn.open_table(ATTACHMENT_TABLE))?;
        for (key, digest) in &plan.rekey {
            let bytes = db_err!(atts.remove(key.as_str()))?.map(|g| g.value().to_vec());
            if let Some(bytes) = bytes
                && db_err!(atts.get(digest.as_str()))?.is_none()
            {
                db_err!(atts.insert(digest.as_str(), bytes.as_slice()))?;
            }
        }
    }
    fault::hit("upgrade:after_attachments")?;

    let mut docs = db_err!(txn.open_table(DOC_TABLE))?;
    let mut revs = db_err!(txn.open_table(REV_DATA_TABLE))?;
    {
        let mut changes = db_err!(txn.open_table(CHANGES_TABLE))?;
        let mut locals = db_err!(txn.open_table(LOCAL_TABLE))?;
        for m in &plan.locals {
            if let Some((local_id, bytes)) = &m.local {
                db_err!(locals.insert(local_id.as_str(), bytes.as_slice()))?;
            }
            for key in &m.body_keys {
                db_err!(revs.remove(key.as_str()))?;
            }
            if let Some(seq) = m.change_seq {
                db_err!(changes.remove(seq))?;
            }
            db_err!(docs.remove(m.id.as_str()))?;
        }
    }
    for (id, bytes) in &plan.doc_rewrites {
        db_err!(docs.insert(id.as_str(), bytes.as_slice()))?;
    }
    for m in &plan.bodies {
        let bytes = db_err!(revs.get(m.keep.as_str()))?.map(|g| g.value().to_vec());
        for key in &m.remove {
            db_err!(revs.remove(key.as_str()))?;
        }
        if let Some(bytes) = bytes {
            db_err!(revs.insert(m.to.as_str(), bytes.as_slice()))?;
        }
    }
    drop((docs, revs));

    {
        let mut table = db_err!(txn.open_table(META_TABLE))?;
        for (key, value) in &plan.meta_entries {
            db_err!(table.insert(key.as_str(), value.as_slice()))?;
        }
        write_meta(&mut table, &plan.meta)?;
    }
    db_err!(txn.delete_table(LEGACY_META_TABLE))?;
    create_current_tables(txn)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------

/// Copy `old`, byte for byte, to `dest`: into `<dest>.partial`, which is
/// compared with the original, synced and only then renamed. On any error the
/// partial copy is removed. Returns a warning if the directory could not be
/// synced after the rename (the backup is complete then, but a crash soon
/// after could undo the rename).
fn back_up(old: &OldFile, path: &Path, dest: &Path) -> Result<Option<String>> {
    if dest.exists() {
        return Err(RouchError::DatabaseError(format!(
            "backup destination {} already exists; nothing was changed. If an earlier \
             upgrade attempt of this file left it there, it is a complete backup (a backup \
             gets its final name only after it has been verified): move it elsewhere to keep \
             it, or choose another backup path, then retry",
            dest.display()
        )));
    }
    let partial = with_suffix(dest, ".partial");
    // Exclusive creation: never overwrite anything, including a partial copy
    // left by an interrupted attempt.
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|e| {
            RouchError::DatabaseError(if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "{} exists: it is left over from an upgrade attempt that was interrupted \
                     while writing the backup. It is not a complete backup, and the database \
                     file was not changed by that attempt: delete it and retry (nothing was \
                     changed)",
                    partial.display()
                )
            } else {
                format!(
                    "cannot create the backup file {}: {} (nothing was changed)",
                    partial.display(),
                    e
                )
            })
        })?;

    let result = (|| -> Result<()> {
        // Before it holds any data: the file may be private.
        copy_ownership(path, &file)?;
        drop(file);
        old.copy_to(&partial)?;
        fault::hit("backup:verify")?;
        fault::hit("backup:before_rename")?;
        if dest.exists() {
            return Err(RouchError::DatabaseError(format!(
                "backup destination {} appeared during the backup",
                dest.display()
            )));
        }
        fs::rename(&partial, dest)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&partial);
        return Err(RouchError::DatabaseError(format!(
            "backup to {} failed: {} (nothing was changed)",
            dest.display(),
            e
        )));
    }
    // The backup is complete under its final name. Only the durability of
    // the rename depends on the directory sync.
    let synced = fault::hit("backup:sync_dir")
        .map_err(|e| std::io::Error::other(e.to_string()))
        .and_then(|()| sync_parent_dir(dest));
    Ok(synced.err().map(|e| {
        format!(
            "the backup {} is complete, but its directory could not be synced after the \
             rename ({}): if the machine crashes soon, the backup may reappear as {}",
            dest.display(),
            e,
            partial.display()
        )
    }))
}

/// Make the creation or rename of `path` durable (a no-op where directories cannot be opened).
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        fs::File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

// ---------------------------------------------------------------------------
// Fault injection (tests only)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod fault {
    use std::cell::RefCell;

    use rouchdb_core::error::{Result, RouchError};

    thread_local! {
        static POINT: RefCell<Option<&'static str>> = const { RefCell::new(None) };
    }

    /// Make the next pass through `point` (on this thread) fail.
    pub(crate) fn set(point: Option<&'static str>) {
        POINT.with(|p| *p.borrow_mut() = point);
    }

    pub(crate) fn hit(point: &str) -> Result<()> {
        if POINT.with(|p| *p.borrow() == Some(point)) {
            return Err(RouchError::DatabaseError(format!(
                "injected failure at {}",
                point
            )));
        }
        Ok(())
    }
}

#[cfg(not(test))]
mod fault {
    use rouchdb_core::error::Result;

    #[inline(always)]
    pub(crate) fn hit(_point: &str) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    // Files of older versions are written with redb 2.
    use redb2::{
        Database, ReadTransaction, ReadableTable as _, TableDefinition, TableHandle as _,
        WriteTransaction,
    };

    use super::*;
    use crate::analyze::{
        ATTACHMENT_TABLE, CHANGES_TABLE, DOC_TABLE, LEGACY_META_TABLE, LOCAL_TABLE, REV_DATA_TABLE,
    };
    use rouchdb_core::document::{
        AllDocsOptions, ChangesOptions, GetAttachmentOptions, GetOptions,
    };
    use rouchdb_core::rev_tree::build_path_from_revs;

    /// Every table of an old file: name -> (key bytes, value bytes).
    type Snapshot = BTreeMap<String, Vec<(Vec<u8>, Vec<u8>)>>;

    fn dump<K: redb2::Key + 'static, V: redb2::Value + 'static>(
        txn: &ReadTransaction,
        def: TableDefinition<K, V>,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let table = txn.open_table(def).unwrap();
        table
            .iter()
            .unwrap()
            .map(|e| {
                let (k, v) = e.unwrap();
                (
                    K::as_bytes(&k.value()).as_ref().to_vec(),
                    V::as_bytes(&v.value()).as_ref().to_vec(),
                )
            })
            .collect()
    }

    /// The contents of a file written with redb 2. Does not modify it.
    fn snapshot(path: &Path) -> Snapshot {
        let old = OldFile::open(path, 1 << 20).unwrap();
        let txn = old.db.begin_read().unwrap();
        let names: Vec<String> = txn
            .list_tables()
            .unwrap()
            .map(|t| t.name().to_string())
            .collect();
        let guarded = names.iter().any(|name| name == "rouchdb_meta");
        names
            .into_iter()
            .map(|name| {
                let rows = if name == "changes" {
                    dump(&txn, TableDefinition::<u64, &[u8]>::new(&name))
                } else if name == "metadata" && guarded {
                    dump(&txn, TableDefinition::<&str, FormatGuard>::new(&name))
                } else {
                    dump(&txn, TableDefinition::<&str, &[u8]>::new(&name))
                };
                (name, rows)
            })
            .collect()
    }

    fn legacy_record(tree: &RevTree, seq: u64) -> Vec<u8> {
        serde_json::to_vec(&LegacyDocRecord {
            rev_tree: legacy_tree_to_serialized(tree),
            seq,
        })
        .unwrap()
    }

    fn hex(i: u64) -> String {
        format!("{:032x}", i)
    }

    fn body(data: serde_json::Value, atts: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(
            &serde_json::json!({"data": data, "deleted": false, "attachments": atts}),
        )
        .unwrap()
    }

    fn att(bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({"content_type": "text/plain", "digest": attachment_digest(bytes), "length": bytes.len()})
    }

    /// Write a file laid out exactly as rouchdb <= 0.4 does (its six tables,
    /// `metadata` as `Table<&str, &[u8]>`, a metadata record without schema),
    /// then let `fill` add records.
    fn legacy_file(path: &Path, fill: impl FnOnce(&WriteTransaction)) {
        let db = Database::create(path).unwrap();
        let txn = db.begin_write().unwrap();
        txn.open_table(DOC_TABLE).unwrap();
        txn.open_table(REV_DATA_TABLE).unwrap();
        txn.open_table(CHANGES_TABLE).unwrap();
        txn.open_table(LOCAL_TABLE).unwrap();
        txn.open_table(ATTACHMENT_TABLE).unwrap();
        txn.open_table(LEGACY_META_TABLE)
            .unwrap()
            .insert(
                META_KEY,
                &br#"{"update_seq":9,"db_uuid":"legacy-uuid"}"#[..],
            )
            .unwrap();
        fill(&txn);
        txn.commit().unwrap();
    }

    fn put(txn: &WriteTransaction, table: TableDefinition<&str, &[u8]>, key: &str, value: &[u8]) {
        txn.open_table(table).unwrap().insert(key, value).unwrap();
    }

    fn change(txn: &WriteTransaction, seq: u64, id: &str) {
        let bytes =
            serde_json::to_vec(&serde_json::json!({"doc_id": id, "deleted": false})).unwrap();
        txn.open_table(CHANGES_TABLE)
            .unwrap()
            .insert(seq, bytes.as_slice())
            .unwrap();
    }

    /// A small but varied 0.4 database:
    /// - `a`: 3 revisions, only the leaf has a body.
    /// - `d`: attachment `f` re-attached (rev 2 -> bytes overwritten by rev 3):
    ///   rev 2's bytes are lost, as in 0.4.
    /// - `e`: attachment only on the old rev 2 (0.4 dropped it on the body
    ///   update of rev 3).
    /// - `_local/cfg`: a local doc written through bulk_docs (2 revisions).
    /// - `_local/gone`: deleted.
    /// - local store: `ck` (a replication checkpoint).
    fn sample_legacy(path: &Path) {
        legacy_file(path, |txn| {
            let tree = |len| {
                vec![build_path_from_revs(
                    len,
                    &(1..=len).rev().map(hex).collect::<Vec<_>>(),
                    NodeOpts::default(),
                    RevStatus::Available,
                )]
            };
            put(txn, DOC_TABLE, "a", &legacy_record(&tree(3), 1));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("a", &format!("3-{}", hex(3))),
                &body(serde_json::json!({"v": 3}), serde_json::json!({})),
            );
            change(txn, 1, "a");

            put(txn, DOC_TABLE, "d", &legacy_record(&tree(3), 2));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("d", &format!("2-{}", hex(2))),
                &body(
                    serde_json::json!({}),
                    serde_json::json!({"f": att(b"old bytes")}),
                ),
            );
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("d", &format!("3-{}", hex(3))),
                &body(
                    serde_json::json!({}),
                    serde_json::json!({"f": att(b"new bytes")}),
                ),
            );
            put(txn, ATTACHMENT_TABLE, "d\0f", b"new bytes");
            change(txn, 2, "d");

            put(txn, DOC_TABLE, "e", &legacy_record(&tree(3), 3));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("e", &format!("2-{}", hex(2))),
                &body(
                    serde_json::json!({"v": 2}),
                    serde_json::json!({"g": att(b"only old")}),
                ),
            );
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("e", &format!("3-{}", hex(3))),
                &body(serde_json::json!({"v": 3}), serde_json::json!({})),
            );
            put(txn, ATTACHMENT_TABLE, "e\0g", b"only old");
            change(txn, 3, "e");

            put(txn, DOC_TABLE, "_local/cfg", &legacy_record(&tree(2), 4));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("_local/cfg", &format!("1-{}", hex(1))),
                &body(serde_json::json!({"theme": "light"}), serde_json::json!({})),
            );
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("_local/cfg", &format!("2-{}", hex(2))),
                &body(serde_json::json!({"theme": "dark"}), serde_json::json!({})),
            );
            change(txn, 4, "_local/cfg");

            let mut deleted = tree(1);
            deleted[0].tree.opts.deleted = true;
            put(txn, DOC_TABLE, "_local/gone", &legacy_record(&deleted, 5));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("_local/gone", &format!("1-{}", hex(1))),
                &serde_json::to_vec(&serde_json::json!({"data": {}, "deleted": true})).unwrap(),
            );
            change(txn, 5, "_local/gone");

            put(txn, LOCAL_TABLE, "ck", br#"{"last_seq":"42"}"#);
        });
    }

    fn new_file(path: &Path) -> PathBuf {
        with_suffix(&fs::canonicalize(path).unwrap(), NEW_FILE_SUFFIX)
    }

    fn with_backup(dest: Option<PathBuf>) -> OpenOptions {
        OpenOptions::new().upgrade(UpgradePolicy::WithBackup(dest))
    }

    fn assert_guarded(path: &Path) {
        use super::LEGACY_META_TABLE;
        use crate::META_TABLE;
        use redb::ReadableDatabase as _;
        let db = redb::Database::open(path).unwrap();
        let txn = db.begin_read().unwrap();
        assert!(txn.open_table(GUARD_TABLE).is_ok());
        // What rouchdb <= 0.4 does first: open `metadata` as bytes. It fails,
        // naming the version the file needs.
        let err = txn
            .open_table(LEGACY_META_TABLE)
            .expect_err("guarded")
            .to_string();
        assert!(err.contains("this file requires rouchdb >= 0.5"), "{err}");
        let meta = read_meta(&txn.open_table(META_TABLE).unwrap()).unwrap();
        assert_eq!(meta.schema, SCHEMA_VERSION);
    }

    #[test]
    fn guard_type_name_never_changes() {
        assert_eq!(
            <FormatGuard as redb::Value>::type_name(),
            redb::TypeName::new("rouchdb-format-2 (this file requires rouchdb >= 0.5)")
        );
    }

    #[tokio::test]
    async fn fresh_file_has_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.redb");
        let db = RedbAdapter::open(&path, "new").unwrap();
        assert!(db.upgrade_report().is_none());
        drop(db);
        assert_guarded(&path);
        // Opening a current file changes none of its tables (redb writes its
        // own bookkeeping when it closes the file).
        let len = fs::metadata(&path).unwrap().len();
        let dir2 = tempfile::tempdir().unwrap();
        let contents = |name| {
            let copy = dir2.path().join(name);
            fs::copy(&path, &copy).unwrap();
            downgrade(&copy, false);
            snapshot(&copy)
        };
        let before = contents("before");
        let db = RedbAdapter::open(&path, "new").unwrap();
        assert_eq!(db.info().await.unwrap().doc_count, 0);
        drop(db);
        assert_eq!(contents("after"), before);
        assert_eq!(fs::metadata(&path).unwrap().len(), len);
    }

    #[tokio::test]
    async fn legacy_file_is_refused_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let before = snapshot(&path);
        let raw = std::fs::read(&path).unwrap();

        let err = RedbAdapter::open(&path, "old").err().expect("refused");
        assert!(
            matches!(err, RouchError::UpgradeRequired { ref path } if path.ends_with("old.redb")),
            "{err}"
        );
        let msg = err.to_string();
        assert!(msg.contains("rouchdb migrate"), "{msg}");
        assert!(msg.contains("not modified"), "{msg}");
        assert!(matches!(
            RedbAdapter::open_with(&path, "old", OpenOptions::new()),
            Err(RouchError::UpgradeRequired { .. })
        ));
        assert_eq!(snapshot(&path), before);
        // Not even redb's header changed.
        assert!(
            std::fs::read(&path).unwrap() == raw,
            "refusing modified the file"
        );
        assert!(!default_backup_path(&path, StoredFormat::Legacy).exists());
    }

    #[tokio::test]
    async fn upgrade_with_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let before = snapshot(&path);

        let db = RedbAdapter::open_with(&path, "old", with_backup(None)).unwrap();
        let backup = default_backup_path(&path, StoredFormat::Legacy);
        assert!(backup.ends_with("old.redb.rouchdb-0.4.bak"));
        let report = db.upgrade_report().unwrap().clone();
        assert_eq!(report.from, StoredFormat::Legacy);
        assert!(report.upgraded);
        assert_eq!(report.backup.as_deref(), Some(backup.as_path()));
        assert_eq!((report.doc_count, report.doc_del_count), (3, 0));
        assert_eq!(report.attachments_rekeyed, 2);
        assert_eq!(report.missing_attachment_refs, 1);
        assert_eq!(report.docs_with_missing_attachments, ["d"]);
        assert_eq!(report.local_docs_moved, 1);
        assert_eq!(report.local_tombstones_dropped, 1);
        assert_eq!(report.revs_normalized, 0);
        // d rev 2, e rev 2 (a's old revisions have no body).
        assert_eq!(report.old_revision_bodies, 2);
        assert_eq!(report.docs_with_old_only_attachments, ["e"]);
        let text = report.to_string();
        assert!(text.contains("first compact()"), "{text}");

        // The backup is the file as it was, and no partial copy is left.
        assert_eq!(snapshot(&backup), before);
        let mut partial = backup.as_os_str().to_owned();
        partial.push(".partial");
        assert!(!Path::new(&partial).exists());

        // The upgraded file reads correctly.
        let a = db.get("a", GetOptions::default()).await.unwrap();
        assert_eq!(a.rev.unwrap().to_string(), format!("3-{}", hex(3)));
        assert_eq!(a.data["v"], 3);
        let bytes = db
            .get_attachment("d", "f", GetAttachmentOptions::default())
            .await
            .unwrap();
        assert_eq!(bytes, b"new bytes");
        let old = db
            .get_attachment(
                "e",
                "g",
                GetAttachmentOptions {
                    rev: Some(format!("2-{}", hex(2))),
                },
            )
            .await
            .unwrap();
        assert_eq!(old, b"only old");
        let info = db.info().await.unwrap();
        assert_eq!((info.doc_count, info.update_seq), (3, Seq::Num(9)));
        let local = db.get("_local/cfg", GetOptions::default()).await.unwrap();
        assert_eq!(local.data["theme"], "dark");
        assert_eq!(local.rev.unwrap().to_string(), "0-2");
        assert_eq!(db.get_local("ck").await.unwrap()["last_seq"], "42");
        drop(db);
        assert_guarded(&path);

        // Upgrading again is a no-op; the file is current.
        let again = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap();
        assert_eq!(again.from, StoredFormat::Current);
        assert!(!again.upgraded);
    }

    #[tokio::test]
    async fn existing_backup_or_unwritable_destination_refuses_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let before = snapshot(&path);

        let taken = dir.path().join("taken.bak");
        std::fs::write(&taken, b"someone's file").unwrap();
        let err = RedbAdapter::open_with(&path, "old", with_backup(Some(taken.clone())))
            .err()
            .expect("refused");
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(std::fs::read(&taken).unwrap(), b"someone's file");

        // A partial copy left by an interrupted backup is never overwritten.
        let interrupted = dir.path().join("i.bak");
        std::fs::write(dir.path().join("i.bak.partial"), b"half").unwrap();
        let err = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(Some(interrupted.clone())))
            .expect_err("refused");
        assert!(
            err.to_string()
                .contains("left over from an upgrade attempt that was interrupted"),
            "{err}"
        );
        assert!(err.to_string().contains("delete it"), "{err}");
        assert_eq!(
            std::fs::read(dir.path().join("i.bak.partial")).unwrap(),
            b"half"
        );
        assert!(!interrupted.exists());

        let nowhere = dir.path().join("missing-dir").join("x.bak");
        let err = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(Some(nowhere.clone())))
            .expect_err("refused");
        assert!(
            err.to_string().contains("cannot create the backup file"),
            "{err}"
        );
        assert!(!nowhere.exists());

        assert_eq!(snapshot(&path), before);
        assert!(matches!(
            RedbAdapter::open(&path, "old"),
            Err(RouchError::UpgradeRequired { .. })
        ));
    }

    #[tokio::test]
    async fn failures_leave_the_file_legacy_and_no_backup_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let before = snapshot(&path);
        let raw = fs::read(&path).unwrap();
        let backup = default_backup_path(&path, StoredFormat::Legacy);
        let mut partial = backup.as_os_str().to_owned();
        partial.push(".partial");

        for point in [
            "backup:verify",
            "backup:before_rename",
            "upgrade:verify",
            "upgrade:after_attachments",
            "upgrade:before_commit",
            "upgrade:before_rename",
        ] {
            fault::set(Some(point));
            let result = RedbAdapter::open_with(&path, "old", with_backup(None));
            fault::set(None);
            let err = result.err().unwrap_or_else(|| panic!("{point}: must fail"));
            assert!(
                err.to_string().contains("injected failure"),
                "{point}: {err}"
            );
            assert!(fs::read(&path).unwrap() == raw, "{point}: file modified");
            assert!(!new_file(&path).exists(), "{point}: new file left behind");
            assert!(!backup.exists(), "{point}: backup left behind");
            assert!(
                !Path::new(&partial).exists(),
                "{point}: partial left behind"
            );
        }

        // Without a backup as well.
        fault::set(Some("upgrade:before_commit"));
        let result = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup);
        fault::set(None);
        assert!(result.is_err());
        assert_eq!(snapshot(&path), before);

        // And the upgrade still works afterwards.
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap();
        assert!(report.upgraded);
        assert_eq!(snapshot(&backup), before);
    }

    /// The dry run reports exactly what the upgrade then does.
    #[tokio::test]
    async fn dry_run_reports_what_the_upgrade_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let mut dry = RedbAdapter::inspect_upgrade(&path).unwrap();
        let real = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap();
        dry.upgraded = true;
        dry.backup = real.backup.clone();
        assert_eq!(dry, real);
    }

    /// A directory that cannot be synced after the backup's rename is a
    /// warning: the backup is complete, the upgrade goes on.
    #[tokio::test]
    async fn a_failed_directory_sync_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let before = snapshot(&path);
        fault::set(Some("backup:sync_dir"));
        let result = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None));
        fault::set(None);
        let report = result.unwrap();
        assert!(report.upgraded);
        let backup = default_backup_path(&path, StoredFormat::Legacy);
        assert_eq!(snapshot(&backup), before);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        let text = report.to_string();
        assert!(text.contains("warning: the backup"), "{text}");
        assert!(text.contains("injected failure"), "{text}");
        assert_guarded(&path);
    }

    /// Nor does the one after the new file gets its name fail the upgrade.
    #[tokio::test]
    async fn a_failed_directory_sync_after_the_upgrade_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        fault::set(Some("upgrade:sync_dir"));
        let result = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None));
        fault::set(None);
        let report = result.unwrap();
        assert!(report.upgraded);
        let text = report.to_string();
        assert!(text.contains("warning: the file was upgraded"), "{text}");
        assert_guarded(&path);
    }

    #[tokio::test]
    async fn a_failed_directory_sync_does_not_fail_the_creation() {
        let dir = tempfile::tempdir().unwrap();
        fault::set(Some("create:sync_dir"));
        let result = RedbAdapter::open(dir.path().join("new.redb"), "new");
        fault::set(None);
        result.unwrap();
    }

    /// A power cut during an upgrade leaves the old file, untouched, or the
    /// new one, complete: nothing but the rename changes what the path holds,
    /// and by then everything in the new file is durable.
    #[tokio::test]
    async fn a_power_cut_during_the_upgrade_never_strands_the_file() {
        use crate::durable_file::recorder::{Event, for_each_image, record_path};
        let dir = tempfile::tempdir().unwrap();
        for (name, write) in [
            ("0.4.redb", sample_legacy as fn(&Path)),
            ("0.5.redb", sample_v05),
        ] {
            let path = dir.path().join(name);
            write(&path);
            let raw = fs::read(&path).unwrap();
            let new = new_file(&path);

            // Up to the rename, the path holds the old file.
            let log = record_path(&new);
            fault::set(Some("upgrade:before_rename"));
            let result = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup);
            fault::set(None);
            result.unwrap_err();
            assert!(fs::read(&path).unwrap() == raw, "{name}");
            assert!(matches!(log.lock().unwrap().last(), Some(Event::Sync)));

            // Whatever a cut leaves of the new file, the next attempt works.
            let mut upgraded = 0;
            let images = for_each_image(&log, |image| {
                let what = format!("{name}: {}", image.description);
                fs::write(&path, &raw).unwrap();
                fs::write(&new, &image.contents).unwrap();
                let report = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup)
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                assert!(report.upgraded && !new.exists(), "{what}");
                upgraded += 1;
            });
            assert!(images > 20 && upgraded == images, "{images}");

            // After the rename, what is durable is the whole new file.
            fs::write(&path, &raw).unwrap();
            let log = record_path(&new);
            RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
            let mut last = Vec::new();
            for_each_image(&log, |image| last = image.contents);
            assert!(last == fs::read(&path).unwrap(), "{name}");
            assert_guarded(&path);
        }
    }

    /// Give a current file the form older versions wrote: with redb 2, and
    /// for a development build (`pre_release`) the metadata in `metadata`.
    pub(crate) fn downgrade(path: &Path, pre_release: bool) {
        use redb::{ReadableDatabase as _, TableHandle as _};
        let old = with_suffix(path, ".downgraded");
        {
            let from = redb::Database::open(path).unwrap();
            let from = from.begin_read().unwrap();
            let to = Database::create(&old).unwrap();
            let to = to.begin_write().unwrap();
            for table in from.list_tables().unwrap() {
                let name = table.name();
                match name {
                    "metadata" => continue,
                    "changes" => {
                        let mut to = to.open_table(CHANGES_TABLE).unwrap();
                        let table = from.open_table(crate::CHANGES_TABLE).unwrap();
                        for entry in table.iter().unwrap() {
                            let (key, value) = entry.unwrap();
                            to.insert(key.value(), value.value()).unwrap();
                        }
                        continue;
                    }
                    _ => {}
                }
                let new_name = match name {
                    "rouchdb_meta" if pre_release => "metadata",
                    _ => name,
                };
                let mut to = to
                    .open_table(TableDefinition::<&str, &[u8]>::new(new_name))
                    .unwrap();
                let table = redb::TableDefinition::<&str, &[u8]>::new(name);
                for entry in from.open_table(table).unwrap().iter().unwrap() {
                    let (key, value) = entry.unwrap();
                    to.insert(key.value(), value.value()).unwrap();
                }
            }
            if !pre_release {
                let guard = TableDefinition::<&str, FormatGuard>::new("metadata");
                to.open_table(guard)
                    .unwrap()
                    .insert(GUARD_KEY, FormatGuard)
                    .unwrap();
            }
            to.commit().unwrap();
        }
        fs::rename(old, path).unwrap();
    }

    /// A file as rouchdb 0.5 writes it.
    fn sample_v05(path: &Path) {
        sample_legacy(path);
        RedbAdapter::upgrade(path, UpgradePolicy::InPlaceNoBackup).unwrap();
        downgrade(path, false);
    }

    /// Issue 61: a 0.5 file is refused untouched, and converted on request
    /// with all of its contents.
    #[tokio::test]
    async fn files_of_0_5_are_refused_then_converted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.redb");
        sample_v05(&path);
        let raw = fs::read(&path).unwrap();
        let before = snapshot(&path);

        for options in [
            OpenOptions::new(),
            OpenOptions::new().upgrade(UpgradePolicy::Refuse),
        ] {
            let error = RedbAdapter::open_with(&path, "app", options).err().unwrap();
            assert!(matches!(error, RouchError::UpgradeRequired { .. }));
            let error = error.to_string();
            assert!(error.contains("rouchdb 0.5 or earlier"), "{error}");
        }
        let dry = RedbAdapter::inspect_upgrade(&path).unwrap();
        assert_eq!((dry.from, dry.upgraded), (StoredFormat::V05, false));
        assert_eq!((dry.doc_count, dry.doc_del_count), (3, 0));
        let text = dry.to_string();
        assert!(text.contains("app.redb.rouchdb-0.5.bak"), "{text}");
        assert!(!text.contains("compact"), "{text}");
        assert!(fs::read(&path).unwrap() == raw, "modified");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let db = RedbAdapter::open_with(&path, "app", with_backup(None)).unwrap();
        let report = db.upgrade_report().unwrap();
        let backup = default_backup_path(&path, StoredFormat::V05);
        assert!(report.upgraded);
        assert_eq!(report.backup.as_deref(), Some(backup.as_path()));
        let text = report.to_string();
        assert!(text.contains("still opens in rouchdb 0.5"), "{text}");
        assert!(fs::read(&backup).unwrap() == raw, "not an exact copy");
        let options = GetOptions::default();
        assert_eq!(db.get("a", options.clone()).await.unwrap().data["v"], 3);
        assert_eq!(db.get_local("ck").await.unwrap()["last_seq"], "42");
        drop(db);
        assert_guarded(&path);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);

        // Every table holds what it held.
        downgrade(&path, false);
        assert_eq!(snapshot(&path), before);
    }

    /// A file that was not closed cleanly is read without repairing it.
    // Windows does not let the file be copied while it is open.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn an_unclean_old_file_is_converted_without_modifying_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.redb");
        sample_v05(&path);
        let before = snapshot(&path);
        let unclean = dir.path().join("unclean.redb");
        {
            // Copied while open, and before the last changes are durable.
            let db = Database::open(&path).unwrap();
            let mut txn = db.begin_write().unwrap();
            txn.set_durability(redb2::Durability::None);
            put(&txn, LOCAL_TABLE, "lost", b"{}");
            txn.commit().unwrap();
            fs::copy(&path, &unclean).unwrap();
        }
        let raw = fs::read(&unclean).unwrap();
        assert!(raw != fs::read(&path).unwrap());
        assert_eq!(RedbAdapter::inspect_upgrade(&unclean).unwrap().doc_count, 3);
        assert!(fs::read(&unclean).unwrap() == raw, "modified");
        let policy = UpgradePolicy::WithBackup(None);
        let backup = RedbAdapter::upgrade(&unclean, policy).unwrap().backup;
        assert!(fs::read(backup.unwrap()).unwrap() == raw);
        downgrade(&unclean, false);
        assert_eq!(snapshot(&unclean), before);
    }

    /// Redb 2 (older versions of rouchdb) and redb 4 see each other's locks.
    #[test]
    fn an_old_file_in_use_is_not_converted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.redb");
        sample_v05(&path);
        let db = Database::open(&path).unwrap();
        for result in [
            RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)),
            RedbAdapter::inspect_upgrade(&path),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("already open"), "{error}");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(db);
        RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        let _db = redb::Database::open(&path).unwrap();
        assert!(matches!(
            Database::open(&path),
            Err(redb2::DatabaseError::DatabaseAlreadyOpen)
        ));
    }

    /// A process that opened the old file before another one converted it
    /// gets the lock afterwards: it must not convert it again.
    #[cfg(unix)]
    #[test]
    fn a_file_converted_meanwhile_is_not_converted_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.redb");
        sample_v05(&path);
        let replaced = dir.path().join("replaced");
        fs::hard_link(&path, &replaced).unwrap();
        RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        assert!(OldFile::open(&path, 1 << 20).is_err());
        // The other hard link still names the old file.
        assert_eq!(
            RedbAdapter::inspect_upgrade(&replaced).unwrap().from,
            StoredFormat::V05
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_upgrade_keeps_links_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir(&data).unwrap();
        let path = data.join("app.redb");
        sample_v05(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("link.redb");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let report = RedbAdapter::upgrade(&link, UpgradePolicy::WithBackup(None)).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        for file in [&path, &report.backup.unwrap()] {
            let mode = fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
        assert_guarded(&path);
    }

    #[test]
    fn a_0_5_file_with_a_foreign_table_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.redb");
        sample_v05(&path);
        {
            let db = Database::open(&path).unwrap();
            let txn = db.begin_write().unwrap();
            put(&txn, TableDefinition::new("mine"), "k", b"v");
            txn.commit().unwrap();
        }
        let raw = fs::read(&path).unwrap();
        let error = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap_err();
        assert!(error.to_string().contains("\"mine\""), "{error}");
        assert!(fs::read(&path).unwrap() == raw, "modified");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Without a backup, the advice does not mention one.
    #[tokio::test]
    async fn the_advice_matches_the_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        let text = report.to_string();
        assert!(text.contains("No backup was written"), "{text}");
        assert!(
            text.contains("rouchdb 0.4 can no longer open this file"),
            "{text}"
        );
        assert!(!text.contains("Keep the backup"), "{text}");

        let path = dir.path().join("old2.redb");
        sample_legacy(&path);
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap();
        let text = report.to_string();
        assert!(text.contains("Keep the backup"), "{text}");
        assert!(text.contains("still opens in rouchdb 0.4"), "{text}");
    }

    #[tokio::test]
    async fn dry_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let before = snapshot(&path);
        let raw = std::fs::read(&path).unwrap();
        let report = RedbAdapter::inspect_upgrade(&path).unwrap();
        assert!(!report.upgraded);
        assert_eq!(report.local_docs_moved, 1);
        assert_eq!(report.doc_count, 3);
        assert_eq!(report.file_size, raw.len() as u64);
        let text = report.to_string();
        assert!(text.contains("dry run"), "{text}");
        assert!(text.contains("three times the file size"), "{text}");
        assert!(text.contains("old.redb.rouchdb-0.4.bak"), "{text}");
        assert!(text.contains("will permanently delete"), "{text}");
        // Only read: not a byte of the file changed (not even its size).
        assert!(
            std::fs::read(&path).unwrap() == raw,
            "the dry run modified the file"
        );
        assert_eq!(snapshot(&path), before);
        assert!(!default_backup_path(&path, StoredFormat::Legacy).exists());
        // Refuse is not an upgrade policy for upgrade().
        assert!(matches!(
            RedbAdapter::upgrade(&path, UpgradePolicy::Refuse),
            Err(RouchError::BadRequest(_))
        ));
        assert!(matches!(
            RedbAdapter::upgrade(dir.path().join("nope.redb"), UpgradePolicy::InPlaceNoBackup),
            Err(RouchError::NotFound(_))
        ));
        assert!(!dir.path().join("nope.redb").exists());
    }

    #[tokio::test]
    async fn local_docs_move_out_of_the_document_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        let db = RedbAdapter::open_with(
            &path,
            "old",
            OpenOptions::new().upgrade(UpgradePolicy::InPlaceNoBackup),
        )
        .unwrap();

        let ids = |rows: Vec<String>| {
            rows.into_iter()
                .filter(|id| id.starts_with("_local/"))
                .count()
        };
        let all = db.all_docs(AllDocsOptions::new()).await.unwrap();
        assert_eq!(ids(all.rows.into_iter().filter_map(|r| r.id).collect()), 0);
        assert_eq!(all.total_rows, 3);
        let changes = db.changes(ChangesOptions::default()).await.unwrap();
        assert_eq!(ids(changes.results.into_iter().map(|r| r.id).collect()), 0);
        assert!(matches!(
            db.get("_local/gone", GetOptions::default()).await,
            Err(RouchError::NotFound(_))
        ));
        // No revision data of the moved documents is left behind.
        {
            let txn = db.inner.db.begin_read().unwrap();
            let revs = txn.open_table(crate::REV_DATA_TABLE).unwrap();
            assert!(rev_data_keys(&revs, "_local/cfg").unwrap().is_empty());
            assert!(rev_data_keys(&revs, "_local/gone").unwrap().is_empty());
        }

        // The moved document is updated like any 0.5 local document.
        let doc = Document {
            id: "_local/cfg".into(),
            rev: Some("0-2".parse().unwrap()),
            deleted: false,
            data: serde_json::json!({"theme": "blue"}),
            attachments: HashMap::new(),
        };
        let r = db
            .bulk_docs(vec![doc], BulkDocsOptions::new())
            .await
            .unwrap();
        assert_eq!(r[0].rev.as_deref(), Some("0-3"), "{:?}", r[0]);
        assert_eq!(db.get_local("cfg").await.unwrap()["theme"], "blue");
    }

    #[tokio::test]
    async fn local_id_collision_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        {
            let db = Database::open(&path).unwrap();
            let txn = db.begin_write().unwrap();
            put(&txn, LOCAL_TABLE, "cfg", br#"{"other":true}"#);
            txn.commit().unwrap();
        }
        let before = snapshot(&path);
        let err =
            RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).expect_err("refused");
        let msg = err.to_string();
        assert!(
            msg.contains("\"_local/cfg\"") && msg.contains("Nothing was changed"),
            "{msg}"
        );
        assert_eq!(snapshot(&path), before);
        assert!(!default_backup_path(&path, StoredFormat::Legacy).exists());
    }

    #[tokio::test]
    async fn upper_case_revisions_are_normalized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        let upper = "ABCDEF0123456789ABCDEF0123456789";
        legacy_file(&path, |txn| {
            let tree = vec![build_path_from_revs(
                2,
                &[upper.to_string(), hex(1)],
                NodeOpts::default(),
                RevStatus::Available,
            )];
            put(txn, DOC_TABLE, "u", &legacy_record(&tree, 1));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("u", &format!("2-{upper}")),
                &body(serde_json::json!({"up": true}), serde_json::json!({})),
            );
            change(txn, 1, "u");
        });
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        assert_eq!(report.revs_normalized, 1);
        let db = RedbAdapter::open(&path, "old").unwrap();
        let doc = db.get("u", GetOptions::default()).await.unwrap();
        let lower = upper.to_ascii_lowercase();
        assert_eq!(doc.rev.unwrap().to_string(), format!("2-{lower}"));
        assert_eq!(doc.data["up"], true);
        // Replicating the same revision again is recognized as known.
        let diff = db
            .revs_diff(HashMap::from([(
                "u".to_string(),
                vec![format!("2-{upper}")],
            )]))
            .await
            .unwrap();
        assert!(diff.results.is_empty(), "{:?}", diff.results);
    }

    fn one_rev_tree() -> RevTree {
        vec![build_path_from_revs(
            1,
            &[hex(1)],
            NodeOpts::default(),
            RevStatus::Available,
        )]
    }

    /// A tree of single-revision roots (conflicting leaves) `(pos-hash,
    /// deleted)`.
    fn leaves_tree(leaves: &[(&str, bool)]) -> RevTree {
        leaves
            .iter()
            .map(|(rev, deleted)| {
                let (pos, hash) = rev.split_once('-').unwrap();
                build_path_from_revs(
                    pos.parse().unwrap(),
                    &[hash.to_string()],
                    NodeOpts { deleted: *deleted },
                    RevStatus::Available,
                )
            })
            .collect()
    }

    fn deleted_body(data: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"data": data, "deleted": true})).unwrap()
    }

    /// The same revision stored under two spellings of its id: merged into
    /// one lower-case revision; an identical body is dropped silently, a
    /// different one is reported, and the body kept is the one of the
    /// spelling 0.4 ranked first.
    #[tokio::test]
    async fn case_duplicates_are_merged_and_differing_bodies_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        let upper = "ABCDEF0123456789ABCDEF0123456789";
        let lower = upper.to_ascii_lowercase();
        let up = format!("1-{upper}");
        let low = format!("1-{lower}");
        legacy_file(&path, |txn| {
            // Identical bodies: nothing to report.
            put(
                txn,
                DOC_TABLE,
                "same",
                &legacy_record(&leaves_tree(&[(&up, false), (&low, false)]), 1),
            );
            // Different bodies, both live leaves: 0.4's winner is the
            // greater id, the lower-case one.
            put(
                txn,
                DOC_TABLE,
                "differ",
                &legacy_record(&leaves_tree(&[(&up, false), (&low, false)]), 2),
            );
            // Different bodies, the lower-case spelling deleted: 0.4's
            // winner is the live upper-case one.
            put(
                txn,
                DOC_TABLE,
                "live-upper",
                &legacy_record(&leaves_tree(&[(&up, false), (&low, true)]), 3),
            );
            // Only the upper-case spelling is in the tree, but a body is
            // stored under both.
            put(
                txn,
                DOC_TABLE,
                "orphan",
                &legacy_record(&leaves_tree(&[(&up, false)]), 4),
            );
            for id in ["same", "differ", "live-upper", "orphan"] {
                let same = id == "same";
                put(
                    txn,
                    REV_DATA_TABLE,
                    &rev_data_key(id, &up),
                    &body(
                        serde_json::json!({"spelling": "upper"}),
                        serde_json::json!({}),
                    ),
                );
                let lower_body = if id == "live-upper" {
                    deleted_body(serde_json::json!({"spelling": "lower"}))
                } else if same {
                    body(
                        serde_json::json!({"spelling": "upper"}),
                        serde_json::json!({}),
                    )
                } else {
                    body(
                        serde_json::json!({"spelling": "lower"}),
                        serde_json::json!({}),
                    )
                };
                put(txn, REV_DATA_TABLE, &rev_data_key(id, &low), &lower_body);
            }
            for (seq, id) in ["same", "differ", "live-upper", "orphan"]
                .iter()
                .enumerate()
            {
                change(txn, seq as u64 + 1, id);
            }
        });
        let before = snapshot(&path);

        let dry = RedbAdapter::inspect_upgrade(&path).unwrap();
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)).unwrap();
        assert_eq!(report.case_duplicate_revs_merged, 4);
        let discarded = |id: &str, rev: &str, kept: &str| DiscardedRevision {
            doc_id: id.into(),
            rev: rev.into(),
            kept: kept.into(),
        };
        assert_eq!(
            report.case_duplicate_bodies_discarded,
            [
                discarded("differ", &up, &low),
                discarded("live-upper", &low, &up),
                discarded("orphan", &low, &up),
            ]
        );
        let text = report.to_string();
        assert!(
            text.contains(&format!(
                "document \"differ\": discarded the body of {up}, kept the body of {low}"
            )),
            "{text}"
        );
        // The dry run found the same.
        assert_eq!(
            dry.case_duplicate_bodies_discarded,
            report.case_duplicate_bodies_discarded
        );
        // The backup has every body.
        let backup = report.backup.clone().unwrap();
        assert_eq!(snapshot(&backup), before);

        let db = RedbAdapter::open(&path, "old").unwrap();
        for (id, spelling, deleted) in [
            ("same", "upper", false),
            ("differ", "lower", false),
            ("live-upper", "upper", false),
            ("orphan", "upper", false),
        ] {
            let doc = db.get(id, GetOptions::default()).await.unwrap();
            assert_eq!(doc.rev.unwrap().to_string(), low, "{id}");
            assert_eq!(doc.data["spelling"], spelling, "{id}");
            assert_eq!(doc.deleted, deleted, "{id}");
            // One revision, no conflict with itself.
            let opened = db
                .get(
                    id,
                    GetOptions {
                        conflicts: true,
                        revs: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert!(opened.data.get("_conflicts").is_none(), "{id}: {opened:?}");
        }
        assert_eq!(db.info().await.unwrap().doc_count, 4);
        // No upper-case key is left.
        let txn = db.inner.db.begin_read().unwrap();
        let revs = txn.open_table(crate::REV_DATA_TABLE).unwrap();
        for entry in revs.iter().unwrap() {
            let (key, _) = entry.unwrap();
            assert!(!key.value().contains(upper), "{:?}", key.value());
        }
    }

    /// The same revision in two places of one tree (a stemmed branch under
    /// one spelling, the full branch under the other) becomes one node that
    /// keeps both histories.
    #[tokio::test]
    async fn case_duplicates_across_branches_are_joined() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        let upper = "ABCDEF0123456789ABCDEF0123456789";
        legacy_file(&path, |txn| {
            let mut tree = vec![build_path_from_revs(
                2,
                &[upper.to_string(), hex(1)],
                NodeOpts::default(),
                RevStatus::Available,
            )];
            // 2-abc.. -> 3-..., stored as its own root.
            tree.push(build_path_from_revs(
                3,
                &[hex(3), upper.to_ascii_lowercase()],
                NodeOpts::default(),
                RevStatus::Available,
            ));
            put(txn, DOC_TABLE, "j", &legacy_record(&tree, 1));
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("j", &format!("3-{}", hex(3))),
                &body(serde_json::json!({"v": 3}), serde_json::json!({})),
            );
            change(txn, 1, "j");
        });
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        assert_eq!(report.case_duplicate_revs_merged, 1);
        assert!(report.case_duplicate_bodies_discarded.is_empty());
        let db = RedbAdapter::open(&path, "old").unwrap();
        let doc = db
            .get(
                "j",
                GetOptions {
                    revs: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(doc.rev.unwrap().to_string(), format!("3-{}", hex(3)));
        // One branch: 3 -> 2 -> 1.
        assert_eq!(
            doc.data["_revisions"]["ids"],
            serde_json::json!([hex(3), upper.to_ascii_lowercase(), hex(1)])
        );
    }

    /// 0.4 compared upper-case ids as written ('B' < 'a'), 0.5 compares the
    /// lower-case ids: the winner of a conflict can change, and is reported.
    #[tokio::test]
    async fn winner_changes_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        let b_upper = format!("2-B{}", "0".repeat(31));
        let a_lower = format!("2-a{}", "0".repeat(31));
        legacy_file(&path, |txn| {
            put(
                txn,
                DOC_TABLE,
                "w",
                &legacy_record(&leaves_tree(&[(&b_upper, false), (&a_lower, false)]), 1),
            );
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("w", &b_upper),
                &body(serde_json::json!({"side": "b"}), serde_json::json!({})),
            );
            put(
                txn,
                REV_DATA_TABLE,
                &rev_data_key("w", &a_lower),
                &body(serde_json::json!({"side": "a"}), serde_json::json!({})),
            );
            change(txn, 1, "w");
            // Upper case, but the same winner.
            put(
                txn,
                DOC_TABLE,
                "u",
                &legacy_record(
                    &leaves_tree(&[(&format!("1-{}", "F".repeat(32)), false)]),
                    2,
                ),
            );
            change(txn, 2, "u");
        });
        let dry = RedbAdapter::inspect_upgrade(&path).unwrap();
        assert_eq!(dry.docs_with_changed_winner, ["w"]);
        assert_eq!(dry.docs_with_changed_winner_count, 1);
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        assert_eq!(report.docs_with_changed_winner, ["w"]);
        assert!(
            report
                .to_string()
                .contains("documents whose winning revision changes (0.5 compares revision ids in lower case): 1: [\"w\"]"),
            "{report}"
        );
        let db = RedbAdapter::open(&path, "old").unwrap();
        let doc = db.get("w", GetOptions::default()).await.unwrap();
        assert_eq!(doc.data["side"], "b");
    }

    /// `_local/` (an empty local name) has no place in 0.5: refused before
    /// anything is written, unless it was deleted.
    #[tokio::test]
    async fn an_empty_local_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        {
            let db = Database::open(&path).unwrap();
            let txn = db.begin_write().unwrap();
            put(
                &txn,
                DOC_TABLE,
                "_local/",
                &legacy_record(&one_rev_tree(), 10),
            );
            put(
                &txn,
                REV_DATA_TABLE,
                &rev_data_key("_local/", &format!("1-{}", hex(1))),
                &body(serde_json::json!({"x": 1}), serde_json::json!({})),
            );
            txn.commit().unwrap();
        }
        let before = snapshot(&path);
        for result in [
            RedbAdapter::inspect_upgrade(&path),
            RedbAdapter::upgrade(&path, UpgradePolicy::WithBackup(None)),
        ] {
            let msg = result.expect_err("refused").to_string();
            assert!(
                msg.contains("\"_local/\"")
                    && msg.contains("Nothing was changed")
                    && msg.contains("delete it with rouchdb 0.4"),
                "{msg}"
            );
        }
        assert_eq!(snapshot(&path), before);
        assert!(!default_backup_path(&path, StoredFormat::Legacy).exists());

        // Once deleted in 0.4 it is a tombstone, which is dropped.
        {
            let db = Database::open(&path).unwrap();
            let txn = db.begin_write().unwrap();
            let mut tree = one_rev_tree();
            tree[0].tree.opts.deleted = true;
            put(&txn, DOC_TABLE, "_local/", &legacy_record(&tree, 10));
            txn.commit().unwrap();
        }
        let report = RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup).unwrap();
        assert_eq!(report.local_tombstones_dropped, 2);
    }

    #[tokio::test]
    async fn corrupt_record_names_the_document_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.redb");
        sample_legacy(&path);
        {
            let db = Database::open(&path).unwrap();
            let txn = db.begin_write().unwrap();
            put(&txn, DOC_TABLE, "zzz", b"{garbage");
            txn.commit().unwrap();
        }
        let before = snapshot(&path);
        let err = RedbAdapter::open_with(&path, "old", with_backup(None))
            .err()
            .expect("refused");
        let msg = err.to_string();
        assert!(
            msg.contains("\"zzz\"") && msg.contains("Nothing was changed"),
            "{msg}"
        );
        assert_eq!(snapshot(&path), before);
        assert!(!default_backup_path(&path, StoredFormat::Legacy).exists());
    }

    /// Files of unreleased 0.5 builds (schema 1 or 2 in the unguarded
    /// `metadata` table, maybe with a security document) are upgraded keeping
    /// the security document.
    #[tokio::test]
    async fn pre_release_files_are_relocated_with_their_security() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dev.redb");
        {
            let db = RedbAdapter::open(&path, "dev").unwrap();
            let doc = Document {
                id: "x".into(),
                rev: None,
                deleted: false,
                data: serde_json::json!({"v": 1}),
                attachments: HashMap::new(),
            };
            db.bulk_docs(vec![doc], BulkDocsOptions::new())
                .await
                .unwrap();
            db.put_security(SecurityDocument {
                admins: rouchdb_core::document::SecurityGroup {
                    names: vec!["alice".into()],
                    roles: vec![],
                },
                ..Default::default()
            })
            .await
            .unwrap();
        }
        make_pre_release(&path);
        // As any older file, only upgraded on request.
        assert!(matches!(
            RedbAdapter::open(&path, "dev"),
            Err(RouchError::UpgradeRequired { .. })
        ));
        let before = snapshot(&path);
        let db = RedbAdapter::open_with(&path, "dev", with_backup(None)).unwrap();
        let report = db.upgrade_report().unwrap().clone();
        assert_eq!(report.from, StoredFormat::PreRelease { schema: 2 });
        // The backup has a name that says 0.4
        // cannot open it.
        let backup = default_backup_path(&path, StoredFormat::PreRelease { schema: 2 });
        assert!(backup.ends_with("dev.redb.rouchdb-0.5-pre.bak"));
        assert!(report.upgraded);
        assert_eq!(report.backup.as_deref(), Some(backup.as_path()));
        assert_eq!(snapshot(&backup), before);
        let text = report.to_string();
        assert!(text.contains("development build"), "{text}");
        assert!(text.contains("rouchdb 0.4 cannot open it"), "{text}");
        assert!(!text.contains("still opens in rouchdb 0.4"), "{text}");
        assert_eq!(db.get_security().await.unwrap().admins.names, ["alice"]);
        assert_eq!(db.info().await.unwrap().doc_count, 1);
        drop(db);
        assert_guarded(&path);
    }

    /// Turn a current file back into the layout of a development build.
    fn make_pre_release(path: &Path) {
        downgrade(path, true);
    }

    #[tokio::test]
    async fn pre_release_files_can_be_upgraded_without_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dev.redb");
        drop(RedbAdapter::open(&path, "dev").unwrap());
        make_pre_release(&path);
        let db = RedbAdapter::open_with(
            &path,
            "dev",
            OpenOptions::new().upgrade(UpgradePolicy::InPlaceNoBackup),
        )
        .unwrap();
        let report = db.upgrade_report().unwrap();
        assert!(report.upgraded && report.backup.is_none());
        let text = report.to_string();
        assert!(text.contains("No backup was written"), "{text}");
        assert!(!text.contains("rouchdb 0.4 can no longer"), "{text}");
        assert!(!default_backup_path(&path, StoredFormat::PreRelease { schema: 2 }).exists());

        // A refusal names the development build, not 0.4.
        drop(db);
        make_pre_release(&path);
        {
            let db = Database::open(&path).unwrap();
            let txn = db.begin_write().unwrap();
            put(
                &txn,
                DOC_TABLE,
                "_local/",
                &legacy_record(&one_rev_tree(), 1),
            );
            txn.commit().unwrap();
        }
        let err = RedbAdapter::open_with(&path, "dev", with_backup(None))
            .err()
            .expect("refused");
        let msg = err.to_string();
        assert!(msg.contains("development build"), "{msg}");
        assert!(!msg.contains("rouchdb 0.4,"), "{msg}");
        assert!(!default_backup_path(&path, StoredFormat::PreRelease { schema: 2 }).exists());
    }

    #[tokio::test]
    async fn newer_legacy_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("odd.redb");
        legacy_file(&path, |txn| {
            let meta =
                serde_json::json!({"update_seq": 1, "db_uuid": "u", "schema": SCHEMA_VERSION + 1});
            put(
                txn,
                LEGACY_META_TABLE,
                META_KEY,
                &serde_json::to_vec(&meta).unwrap(),
            );
        });
        let before = snapshot(&path);
        let err = RedbAdapter::open_with(&path, "odd", with_backup(None))
            .err()
            .expect("refused");
        assert!(err.to_string().contains("newer"), "{err}");
        assert_eq!(snapshot(&path), before);
    }

    #[tokio::test]
    async fn foreign_redb_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.redb");
        {
            let db = Database::create(&path).unwrap();
            let txn = db.begin_write().unwrap();
            put(&txn, TableDefinition::new("mine"), "k", b"v");
            txn.commit().unwrap();
        }
        let err = RedbAdapter::open_with(&path, "other", with_backup(None))
            .err()
            .expect("refused");
        assert!(err.to_string().contains("not a rouchdb database"), "{err}");
        let before = snapshot(&path);
        assert_eq!(before.keys().collect::<Vec<_>>(), ["mine"]);
    }

    /// A later format replaces the guard with another type: its name is
    /// reported, and the file is not touched.
    #[tokio::test]
    async fn unknown_future_guard_is_reported() {
        #[derive(Debug)]
        struct FutureGuard;
        impl redb::Value for FutureGuard {
            type SelfType<'a>
                = FutureGuard
            where
                Self: 'a;
            type AsBytes<'a>
                = [u8; 0]
            where
                Self: 'a;
            fn fixed_width() -> Option<usize> {
                Some(0)
            }
            fn from_bytes<'a>(_: &'a [u8]) -> FutureGuard
            where
                Self: 'a,
            {
                FutureGuard
            }
            fn as_bytes<'a, 'b: 'a>(_: &'a FutureGuard) -> [u8; 0]
            where
                Self: 'b,
            {
                []
            }
            fn type_name() -> redb::TypeName {
                redb::TypeName::new("rouchdb-format-3 (this file requires rouchdb >= 9.9)")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future.redb");
        {
            let db = redb::Database::create(&path).unwrap();
            let txn = db.begin_write().unwrap();
            txn.open_table(redb::TableDefinition::<&str, FutureGuard>::new("metadata"))
                .unwrap();
            txn.commit().unwrap();
        }
        let err = RedbAdapter::open(&path, "future").err().expect("refused");
        assert!(err.to_string().contains("requires rouchdb >= 9.9"), "{err}");
    }
}
