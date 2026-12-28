//! Opening redb files so that a power cut while one is being created never
//! leaves a file that cannot be opened again.
//!
//! redb writes its magic number last. Until then a new file is not empty and
//! not a database, so every later open refuses it, although it holds
//! nothing. [`DurableFile`] sits between redb and the file: a file being
//! created starts with [`CREATING`], so an unfinished one is recognized and
//! started again. A finished file is byte for byte what redb writes.

use std::fs;
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use redb::backends::FileBackend;
use redb::{BackendError, Builder, Database, DatabaseError, StorageBackend};
use rouchdb_core::error::{Result, RouchError};

/// What a file starts with while it is being created, in the place of redb's
/// magic number (same length). Later versions have to recognize the files
/// that this one leaves unfinished: do not change it.
pub(crate) const CREATING: [u8; 9] = *b"rouchdb\x1a\n";

/// What a finished redb file starts with (redb does not export it).
pub(crate) const REDB_MAGIC: [u8; 9] = *b"redb\x1a\n\xa9\r\n";

/// Whether a file of `len` bytes with this `start` (as many bytes as
/// [`CREATING`] has, or the whole file) is empty, or its creation was
/// interrupted: it holds nothing, and can be started again.
pub(crate) fn is_unfinished(len: u64, start: &[u8]) -> bool {
    // Without the marker: its own write was cut after the file got its
    // length (or the file is empty).
    start == CREATING || (len <= CREATING.len() as u64 && start.iter().all(|byte| *byte == 0))
}

pub(crate) fn unfinished_message(path: &Path) -> String {
    format!(
        "{}: the file holds no database (it is empty, or its creation was interrupted)",
        path.display()
    )
}

/// Forward redb's locking to the wrapped file: without it, nothing would
/// lock the file.
macro_rules! forward_locks {
    ($file:ident) => {
        fn close(&self) -> io::Result<()> {
            self.$file.close()
        }
        fn try_lock_range(
            &self,
            start: Bound<u64>,
            end: Bound<u64>,
        ) -> std::result::Result<bool, BackendError> {
            self.$file.try_lock_range(start, end)
        }
        fn try_lock_shared_range(
            &self,
            start: Bound<u64>,
            end: Bound<u64>,
        ) -> std::result::Result<bool, BackendError> {
            self.$file.try_lock_shared_range(start, end)
        }
        fn lock_range(
            &self,
            start: Bound<u64>,
            end: Bound<u64>,
        ) -> std::result::Result<(), BackendError> {
            self.$file.lock_range(start, end)
        }
        fn lock_shared_range(
            &self,
            start: Bound<u64>,
            end: Bound<u64>,
        ) -> std::result::Result<(), BackendError> {
            self.$file.lock_shared_range(start, end)
        }
        fn unlock_range(
            &self,
            start: Bound<u64>,
            end: Bound<u64>,
        ) -> std::result::Result<(), BackendError> {
            self.$file.unlock_range(start, end)
        }
        fn query_lock_range(
            &self,
            start: Bound<u64>,
            end: Bound<u64>,
        ) -> std::result::Result<bool, BackendError> {
            self.$file.query_lock_range(start, end)
        }
    };
}

/// The file of a redb database.
#[derive(Debug)]
struct DurableFile {
    file: Box<dyn StorageBackend>,
    /// Create a database in an empty or unfinished file (else refuse it).
    create: bool,
    /// The file still starts with [`CREATING`].
    creating: AtomicBool,
    /// Set once the start of the file has been checked.
    checked: AtomicBool,
    /// Why the file was refused.
    refusal: Arc<OnceLock<Refusal>>,
}

#[derive(Debug, Clone, Copy)]
enum Refusal {
    Unfinished,
    NotADatabase,
}

impl DurableFile {
    /// Refuse a file that is not a database, and mark one that redb is
    /// about to initialize.
    fn check(&self) -> io::Result<()> {
        let len = self.file.len()?;
        let mut start = vec![0; len.min(CREATING.len() as u64) as usize];
        self.file.read(0, &mut start)?;
        let refusal = if is_unfinished(len, &start) {
            if self.create {
                self.file.set_len(CREATING.len() as u64)?;
                self.file.write(0, &CREATING)?;
                self.file.sync_data()?;
                self.creating.store(true, Ordering::Release);
                return Ok(());
            }
            Refusal::Unfinished
        } else if start != REDB_MAGIC {
            Refusal::NotADatabase
        } else {
            return Ok(());
        };
        let _ = self.refusal.set(refusal);
        Err(io::Error::other("not a database"))
    }
}

impl StorageBackend for DurableFile {
    fn len(&self) -> io::Result<u64> {
        // redb asks for the length first, once it holds the lock: before
        // that, another process may be creating the file.
        if !self.checked.load(Ordering::Acquire) {
            self.check()?;
            self.checked.store(true, Ordering::Release);
        }
        let len = self.file.len()?;
        // redb only initializes an empty file.
        if len == CREATING.len() as u64 && self.creating.load(Ordering::Acquire) {
            return Ok(0);
        }
        Ok(len)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.file.read(offset, out)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if offset == 0 && self.creating.load(Ordering::Acquire) {
            // redb writes the header twice: without its magic number (zeros),
            // and with it once everything else is durable.
            if let Some(rest) = data.strip_prefix(&[0; CREATING.len()]) {
                return self.file.write(0, &[&CREATING, rest].concat());
            }
            self.file.write(0, data)?;
            self.creating.store(false, Ordering::Release);
            return Ok(());
        }
        self.file.write(offset, data)
    }

    forward_locks!(file);
}

/// What [`create`] and [`open`] find.
pub(crate) enum Opened {
    Database(Database),
    /// The file was written with redb 2 (rouchdb 0.5 or earlier). It was
    /// only read.
    OldFileFormat,
}

/// Open the database at `path`, creating it if there is no file, or an empty
/// or unfinished one.
pub(crate) fn create(builder: &Builder, path: &Path) -> Result<Opened> {
    open_file(builder, path, true)
}

/// Open the existing database at `path`. An empty or unfinished file is
/// refused and left as it is.
pub(crate) fn open(builder: &Builder, path: &Path) -> Result<Opened> {
    open_file(builder, path, false)
}

/// Make everything written to the closed file at `path` durable.
pub(crate) fn sync_all(path: &Path) -> io::Result<()> {
    // For writing: Windows cannot flush a file opened read-only.
    fs::OpenOptions::new().write(true).open(path)?.sync_all()?;
    #[cfg(test)]
    recorder::synced(path);
    Ok(())
}

/// Refuse a file that another program has open.
///
/// redb does it too, but on Windows it waits, without a limit, for a byte
/// that redb 2 (rouchdb 0.5 and earlier) locks with the rest of the file for
/// as long as it has it open. This lock is released before redb takes its
/// own; if another open meets it, redb tries again.
#[cfg(windows)]
fn refuse_locked(file: &fs::File) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(file.unlock()?),
        Err(fs::TryLockError::WouldBlock) => Err(RouchError::DatabaseError(
            DatabaseError::DatabaseAlreadyOpen.to_string(),
        )),
        // redb decides what to do without locks.
        Err(fs::TryLockError::Error(_)) => Ok(()),
    }
}

fn open_file(builder: &Builder, path: &Path, create: bool) -> Result<Opened> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    if create {
        options.create(true).truncate(false);
    }
    let file = db_err!(options.open(path).map_err(DatabaseError::from))?;
    #[cfg(windows)]
    refuse_locked(&file)?;
    let file: Box<dyn StorageBackend> = Box::new(db_err!(FileBackend::new(file))?);
    #[cfg(test)]
    let file = recorder::wrap(file, path);
    let refusal = Arc::new(OnceLock::new());
    let file = DurableFile {
        file,
        create,
        creating: AtomicBool::new(false),
        checked: AtomicBool::new(false),
        refusal: refusal.clone(),
    };
    match (builder.create_with_backend(file), refusal.get()) {
        (Ok(db), _) => Ok(Opened::Database(db)),
        (Err(DatabaseError::UpgradeRequired(_)), _) => Ok(Opened::OldFileFormat),
        (Err(_), Some(Refusal::Unfinished)) => {
            Err(RouchError::DatabaseError(unfinished_message(path)))
        }
        (Err(_), Some(Refusal::NotADatabase)) => Err(RouchError::DatabaseError(format!(
            "{}: not a rouchdb database, or one whose creation was interrupted under rouchdb \
             0.5.1 or earlier (such a file holds no data and can be deleted); the file was not \
             modified",
            path.display()
        ))),
        (Err(e), None) => Err(RouchError::DatabaseError(e.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Power cuts (tests only)
// ---------------------------------------------------------------------------

/// Records what is done to a file, and rebuilds the files that a power cut
/// could have left.
#[cfg(test)]
pub(crate) mod recorder {
    use std::cell::RefCell;
    use std::io;
    use std::ops::Bound;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use redb::{BackendError, StorageBackend};

    #[derive(Debug, Clone)]
    pub(crate) enum Event {
        /// The contents when the file was opened.
        Opened(Vec<u8>),
        SetLen(u64),
        Write(u64, Vec<u8>),
        Sync,
        /// The test was told that one more write succeeded.
        Acknowledged,
    }

    pub(crate) type Log = Arc<Mutex<Vec<Event>>>;

    thread_local! {
        static NEXT: RefCell<Option<Log>> = const { RefCell::new(None) };
        static PATH: RefCell<Option<(PathBuf, Log)>> = const { RefCell::new(None) };
    }

    /// Record the next file opened on this thread (only that one).
    pub(crate) fn record_next() -> Log {
        let log = Log::default();
        NEXT.with(|next| *next.borrow_mut() = Some(log.clone()));
        log
    }

    /// Record what happens to the file at `path` whenever it is opened on
    /// this thread.
    pub(crate) fn record_path(path: &Path) -> Log {
        let log = Log::default();
        PATH.set(Some((path.to_path_buf(), log.clone())));
        log
    }

    fn log_of(path: &Path) -> Option<Log> {
        PATH.with_borrow(|recorded| match recorded {
            Some((recorded, log)) if recorded == path => Some(log.clone()),
            _ => None,
        })
    }

    pub(super) fn synced(path: &Path) {
        if let Some(log) = log_of(path) {
            log.lock().unwrap().push(Event::Sync);
        }
    }

    pub(super) fn wrap(file: Box<dyn StorageBackend>, path: &Path) -> Box<dyn StorageBackend> {
        let Some(log) = NEXT.take().or_else(|| log_of(path)) else {
            return file;
        };
        let mut contents = vec![0; file.len().unwrap() as usize];
        file.read(0, &mut contents).unwrap();
        log.lock().unwrap().push(Event::Opened(contents));
        Box::new(Recorder { file, log })
    }

    #[derive(Debug)]
    struct Recorder {
        file: Box<dyn StorageBackend>,
        log: Log,
    }

    impl StorageBackend for Recorder {
        fn len(&self) -> io::Result<u64> {
            self.file.len()
        }
        fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
            self.file.read(offset, out)
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.log.lock().unwrap().push(Event::SetLen(len));
            self.file.set_len(len)
        }
        // Tests do not lose power: skip the sync, which is slow.
        fn sync_data(&self) -> io::Result<()> {
            self.log.lock().unwrap().push(Event::Sync);
            Ok(())
        }
        fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            let event = Event::Write(offset, data.to_vec());
            self.log.lock().unwrap().push(event);
            self.file.write(offset, data)
        }
        forward_locks!(file);
    }

    /// A file that a power cut can leave.
    pub(crate) struct Image {
        pub(crate) contents: Vec<u8>,
        /// How many writes had been acknowledged.
        pub(crate) acknowledged: usize,
        pub(crate) description: String,
    }

    /// Whether an operation (and its position) since the last sync reached the
    /// disk.
    type Reached = fn(usize, &Event) -> bool;

    const REACHED: [(&str, Reached); 8] = [
        ("nothing", |_, _| false),
        ("everything", |_, _| true),
        ("only the header", |_, e| is_header(e)),
        ("only the length", |_, e| is_length(e)),
        ("the length and the header", |_, e| {
            is_length(e) || is_header(e)
        }),
        ("all but the header", |_, e| !is_header(e)),
        ("all but the length", |_, e| !is_length(e)),
        ("every other write", |i, e| is_length(e) || i % 2 == 0),
    ];

    fn is_header(event: &Event) -> bool {
        matches!(event, Event::Write(0, _))
    }

    fn is_length(event: &Event) -> bool {
        matches!(event, Event::SetLen(_))
    }

    fn apply(contents: &mut Vec<u8>, event: &Event, torn: bool) {
        match event {
            Event::SetLen(len) => contents.resize(*len as usize, 0),
            Event::Write(offset, data) => {
                let start = *offset as usize;
                // The header fits in a disk sector, so it is never torn.
                let written = if torn && start != 0 {
                    data.len() / 2
                } else {
                    data.len()
                };
                // The marker of a new file is written after `set_len`, so no
                // write extends the file: what lies past its end is lost.
                let end = (start + written).min(contents.len());
                if start < end {
                    contents[start..end].copy_from_slice(&data[..end - start]);
                }
            }
            _ => unreachable!(),
        }
    }

    /// Call `check` with every image, for a cut at each sync and at the end.
    pub(crate) fn for_each_image(log: &Log, mut check: impl FnMut(Image)) -> usize {
        let mut events = log.lock().unwrap().clone();
        events.push(Event::Sync);
        let mut durable = Vec::new();
        let mut pending: Vec<Event> = Vec::new();
        let (mut acknowledged, mut syncs, mut images) = (0, 0, 0);
        for event in events {
            match event {
                Event::Opened(contents) => durable = contents,
                Event::Acknowledged => acknowledged += 1,
                Event::Sync => {
                    syncs += 1;
                    let mut image = |what: &str, torn: bool, reached: Reached| {
                        let mut contents = durable.clone();
                        for (i, event) in pending.iter().enumerate() {
                            if reached(i, event) {
                                apply(&mut contents, event, torn);
                            }
                        }
                        images += 1;
                        check(Image {
                            contents,
                            acknowledged,
                            description: format!("cut at sync {syncs}, {what} reached the disk"),
                        });
                    };
                    for (what, reached) in REACHED {
                        image(what, false, reached);
                    }
                    image("half of every page", true, |_, _| true);
                    for event in pending.drain(..) {
                        apply(&mut durable, &event, false);
                    }
                }
                event => pending.push(event),
            }
        }
        images
    }
}

#[cfg(test)]
mod tests {
    use rouchdb_core::adapter::Adapter;
    use rouchdb_core::document::{BulkDocsOptions, Document, GetOptions};

    use super::recorder::{Event, for_each_image, record_next};
    use super::*;
    use crate::{RedbAdapter, UpgradePolicy};

    async fn put(db: &RedbAdapter, id: &str, size: usize) {
        let doc = serde_json::json!({"_id": id, "data": "x".repeat(size)});
        let results = db
            .bulk_docs(
                vec![Document::from_json(doc).unwrap()],
                BulkDocsOptions::new(),
            )
            .await
            .unwrap();
        assert!(results[0].ok, "{results:?}");
    }

    /// Issue 39: whatever part of the pending operations a power cut lets
    /// through, the file opens, holds every acknowledged document and can be
    /// written to.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_power_cut_never_strands_the_file() {
        const DOCS: usize = 6;
        let dir = tempfile::tempdir().unwrap();
        let log = record_next();
        let db = RedbAdapter::open(dir.path().join("db.redb"), "db").unwrap();
        for i in 0..DOCS {
            put(&db, &format!("doc{i}"), 300_000).await;
            log.lock().unwrap().push(Event::Acknowledged);
        }
        db.compact().await.unwrap();
        drop(db);

        let lengths: Vec<u64> = log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                Event::SetLen(len) => Some(*len),
                _ => None,
            })
            .collect();
        let growths = lengths.windows(2).filter(|w| w[1] > w[0]).count();
        assert!(growths >= 2, "the file has to grow: {lengths:?}");

        let handle = tokio::runtime::Handle::current();
        let path = dir.path().join("image.redb");
        let images = tokio::task::block_in_place(|| {
            for_each_image(&log, |image| {
                fs::write(&path, &image.contents).unwrap();
                let what = image.description;
                record_next(); // skips the syncs
                let db = RedbAdapter::open(&path, "db").unwrap_or_else(|e| panic!("{what}: {e}"));
                handle.block_on(async {
                    for i in 0..image.acknowledged {
                        let id = format!("doc{i}");
                        let doc = db.get(&id, GetOptions::default()).await;
                        let doc = doc.unwrap_or_else(|e| panic!("{what}: {id}: {e}"));
                        assert_eq!(doc.data["data"].as_str().unwrap().len(), 300_000, "{what}");
                    }
                    put(&db, "after", 10).await;
                });
            })
        });
        assert!(images > 100, "{images}");
    }

    /// The unfinished files that `open` starts again; `upgrade` and
    /// `inspect_upgrade` never create a database in them.
    #[tokio::test]
    async fn unfinished_files_are_created_again_only_by_open() {
        let mut marked = CREATING.to_vec();
        marked.resize(1 << 20, 7);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        for contents in [vec![], vec![0; 4], vec![0; 9], CREATING.to_vec(), marked] {
            fs::write(&path, &contents).unwrap();
            for result in [
                RedbAdapter::upgrade(&path, UpgradePolicy::InPlaceNoBackup),
                RedbAdapter::inspect_upgrade(&path),
            ] {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("holds no database"), "{error}");
                assert_eq!(fs::read(&path).unwrap(), contents);
            }
            let db = RedbAdapter::open(&path, "db").unwrap();
            put(&db, "a", 10).await;
            drop(db);
            let db = RedbAdapter::open(&path, "db").unwrap();
            assert_eq!(db.info().await.unwrap().doc_count, 1);
            drop(db);
            // Finished: nothing distinguishes it from a file of redb's own.
            assert!(fs::read(&path).unwrap().starts_with(b"redb"));
            redb::Database::open(&path).unwrap();
        }
    }

    #[test]
    fn other_files_are_never_modified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        for contents in [
            b"notes".to_vec(),
            b"some other file".to_vec(),
            CREATING[..8].to_vec(),
            vec![0; 10],
            vec![0; 1 << 20],
        ] {
            fs::write(&path, &contents).unwrap();
            let error = RedbAdapter::open(&path, "db").err().unwrap().to_string();
            assert!(error.contains("not a rouchdb database"), "{error}");
            assert!(error.contains("db.redb"), "{error}");
            let error = RedbAdapter::inspect_upgrade(&path).unwrap_err().to_string();
            assert!(error.contains("not a rouchdb database"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), contents);
        }
    }

    #[test]
    fn a_file_in_use_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        let _db = RedbAdapter::open(&path, "db").unwrap();
        for error in [
            RedbAdapter::open(&path, "db").err().unwrap(),
            RedbAdapter::inspect_upgrade(&path).unwrap_err(),
        ] {
            assert!(error.to_string().contains("already open"), "{error}");
        }
    }
}
