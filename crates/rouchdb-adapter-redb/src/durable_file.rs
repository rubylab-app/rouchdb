//! Opening redb files so that a power cut never leaves one that cannot be
//! opened again.
//!
//! redb 2.x has two windows in which losing power (not just the process)
//! strands the file, although nothing committed is lost:
//!
//! - **Growth.** A commit that needs a larger file extends it and writes a
//!   header describing the larger layout, with one sync for both. If only the
//!   header reaches the disk, every later open panics. redb 4.2 fixed this
//!   (cberner/redb@fd82ced), but cannot open the files redb 2.x writes.
//! - **Creation.** redb writes its magic number last. Until then the file is
//!   not empty and not a database, so every later open refuses it.
//!
//! [`DurableFile`] sits between redb and the file and closes both: a larger
//! length is durable before anything written after it, and a file being
//! created starts with [`CREATING`], so an unfinished one is recognized and
//! started again. A finished file is byte for byte what redb writes.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use redb::backends::FileBackend;
use redb::{Builder, Database, DatabaseError, StorageBackend};
use rouchdb_core::error::{Result, RouchError};

/// What a file starts with while it is being created, in the place of redb's
/// magic number (same length). Later versions have to recognize the files
/// that this one leaves unfinished: do not change it.
const CREATING: [u8; 9] = *b"rouchdb\x1a\n";

/// What a finished redb file starts with (redb does not export it).
const REDB_MAGIC: [u8; 9] = *b"redb\x1a\n\xa9\r\n";

/// The file of a redb database.
#[derive(Debug)]
struct DurableFile {
    /// Holds redb's lock on the file.
    file: Box<dyn StorageBackend>,
    /// The file still starts with [`CREATING`].
    creating: AtomicBool,
}

impl DurableFile {
    /// The first bytes, as many as [`CREATING`] has or the whole file.
    fn start(&self) -> io::Result<Vec<u8>> {
        let len = self.file.len()?.min(CREATING.len() as u64);
        self.file.read(0, len as usize)
    }

    /// Whether the file is empty, or a creation of it was interrupted: it
    /// holds nothing, and can be started again.
    fn is_unfinished(&self) -> io::Result<bool> {
        let len = self.file.len()?;
        let start = self.start()?;
        // Without the marker: its own write was cut after the file got its
        // length (or the file is empty).
        Ok(start == CREATING
            || (len <= CREATING.len() as u64 && start.iter().all(|byte| *byte == 0)))
    }

    /// Make the file one that redb initializes.
    fn start_creation(&self) -> io::Result<()> {
        self.file.set_len(CREATING.len() as u64)?;
        self.file.write(0, &CREATING)?;
        self.file.sync_data(false)?;
        self.creating.store(true, Ordering::Release);
        Ok(())
    }
}

impl StorageBackend for DurableFile {
    fn len(&self) -> io::Result<u64> {
        let len = self.file.len()?;
        // redb only initializes an empty file.
        if len == CREATING.len() as u64 && self.creating.load(Ordering::Acquire) {
            return Ok(0);
        }
        Ok(len)
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.file.read(offset, len)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let grows = len > self.file.len()?;
        self.file.set_len(len)?;
        // Not needed to shrink: redb first syncs the header of the smaller
        // layout, and a file longer than its layout opens.
        if grows {
            self.file.sync_data(false)?;
        }
        Ok(())
    }

    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        self.file.sync_data(eventual)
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
}

/// [`Builder::create`]: open the database at `path`, creating it if there is
/// no file, or an empty or unfinished one.
pub(crate) fn create(builder: &Builder, path: &Path) -> Result<Database> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = lock(io_err(options.open(path))?)?;
    if io_err(file.is_unfinished())? {
        io_err(file.start_creation())?;
    }
    open_locked(builder, file, path)
}

/// [`Builder::open`]: open the existing database at `path`. An empty or
/// unfinished file is refused and left as it is.
pub(crate) fn open(builder: &Builder, path: &Path) -> Result<Database> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    let file = lock(io_err(options.open(path))?)?;
    // Under the lock: another process may be creating the file.
    if io_err(file.is_unfinished())? {
        return Err(RouchError::DatabaseError(format!(
            "{}: the file holds no database (it is empty, or its creation was interrupted)",
            path.display()
        )));
    }
    open_locked(builder, file, path)
}

/// Report an I/O error as redb's own functions do.
fn io_err<T>(result: io::Result<T>) -> Result<T> {
    result.map_err(|e| RouchError::DatabaseError(DatabaseError::from(e).to_string()))
}

fn lock(file: fs::File) -> Result<DurableFile> {
    let file: Box<dyn StorageBackend> =
        Box::new(FileBackend::new(file).map_err(|e| RouchError::DatabaseError(e.to_string()))?);
    #[cfg(test)]
    let file = recorder::wrap(file);
    Ok(DurableFile {
        file,
        creating: AtomicBool::new(false),
    })
}

/// Open a file that is a database, or that [`DurableFile::start_creation`]
/// has just started.
fn open_locked(builder: &Builder, file: DurableFile, path: &Path) -> Result<Database> {
    // Checked here because redb 2.3 initializes a database over any file
    // that is not one.
    if !file.creating.load(Ordering::Acquire) && io_err(file.start())? != REDB_MAGIC {
        return Err(RouchError::DatabaseError(format!(
            "{}: not a rouchdb database, or one whose creation was interrupted under rouchdb \
             0.5.1 or earlier (such a file holds no data and can be deleted); the file was not \
             modified",
            path.display()
        )));
    }
    db_err!(builder.create_with_backend(file))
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
    use std::sync::{Arc, Mutex};

    use redb::StorageBackend;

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
    }

    /// Record the next file opened on this thread (only that one).
    pub(crate) fn record_next() -> Log {
        let log = Log::default();
        NEXT.with(|next| *next.borrow_mut() = Some(log.clone()));
        log
    }

    pub(super) fn wrap(file: Box<dyn StorageBackend>) -> Box<dyn StorageBackend> {
        let Some(log) = NEXT.with(|next| next.borrow_mut().take()) else {
            return file;
        };
        let contents = file.read(0, file.len().unwrap() as usize).unwrap();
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
        fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
            self.file.read(offset, len)
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.log.lock().unwrap().push(Event::SetLen(len));
            self.file.set_len(len)
        }
        // Tests do not lose power: skip the sync, which is slow.
        fn sync_data(&self, _eventual: bool) -> io::Result<()> {
            self.log.lock().unwrap().push(Event::Sync);
            Ok(())
        }
        fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            let event = Event::Write(offset, data.to_vec());
            self.log.lock().unwrap().push(event);
            self.file.write(offset, data)
        }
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

    /// A larger length is durable before anything else is written; a smaller
    /// one costs no sync.
    #[test]
    fn only_growing_syncs() {
        let dir = tempfile::tempdir().unwrap();
        let log = record_next();
        let file = lock(fs::File::create_new(dir.path().join("f")).unwrap()).unwrap();
        for len in [100, 200, 200, 50] {
            file.set_len(len).unwrap();
        }
        let events: Vec<_> = log.lock().unwrap()[1..]
            .iter()
            .map(|event| match event {
                Event::SetLen(len) => *len,
                Event::Sync => 0,
                event => panic!("{event:?}"),
            })
            .collect();
        assert_eq!(events, [100, 0, 200, 0, 200, 50]);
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
