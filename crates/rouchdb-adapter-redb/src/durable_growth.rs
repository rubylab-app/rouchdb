//! Makes the growth of a redb file crash safe.
//!
//! redb 2.x grows its file with `set_len` and later writes a header describing
//! the larger layout, without syncing in between. If the machine loses power
//! when the header has reached the disk but the new length has not, every
//! later open panics (`storage.raw_file_len()? >= header.layout().len()`),
//! although all committed data is intact. redb 4.2 fixed it by syncing right
//! after the growth (cberner/redb@fd82ced); redb >= 3 cannot open the files
//! redb 2 writes, so the same sync is done here, below redb: the file format
//! does not change.

use std::fs;
use std::io;
use std::path::Path;

use redb::backends::FileBackend;
use redb::{Builder, Database, DatabaseError, StorageBackend};

/// A [`StorageBackend`] that has made a larger length durable when `set_len` returns.
#[derive(Debug)]
struct DurableGrowth<B>(B);

impl<B: StorageBackend> StorageBackend for DurableGrowth<B> {
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.0.read(offset, len)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let grows = len > self.0.len()?;
        self.0.set_len(len)?;
        // redb shrinks the file only after the header of the smaller layout
        // is durable, so shrinking needs no sync.
        if grows {
            self.0.sync_data(false)?;
        }
        Ok(())
    }

    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        self.0.sync_data(eventual)
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.0.write(offset, data)
    }
}

/// [`Builder::create`]: open the file at `path`, creating it if needed.
pub(crate) fn create(builder: &Builder, path: &Path) -> Result<Database, DatabaseError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    builder.create_with_backend(DurableGrowth(FileBackend::new(file)?))
}

/// [`Builder::open`]: open an existing database. Like redb, refuses an empty
/// file instead of initializing a database in it.
pub(crate) fn open(builder: &Builder, path: &Path) -> Result<Database, DatabaseError> {
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    if file.metadata()?.len() == 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidData).into());
    }
    builder.create_with_backend(DurableGrowth(FileBackend::new(file)?))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use redb::{ReadableTable, TableDefinition};

    use super::*;

    const TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("t");
    const HEADER: usize = 4096;

    #[derive(Debug, Default)]
    struct Disk {
        /// What the program sees.
        live: Vec<u8>,
        /// What the last completed sync made durable.
        durable: Vec<u8>,
        /// Files a power cut during a sync can leave, once `record` is set.
        crashes: Vec<Vec<u8>>,
        record: bool,
    }

    /// An in-memory file that records, at every sync, the images a power cut
    /// at that moment can leave.
    #[derive(Debug, Clone, Default)]
    struct CrashingFile(Arc<Mutex<Disk>>);

    impl CrashingFile {
        fn holding(image: Vec<u8>) -> Self {
            let file = Self::default();
            file.0.lock().unwrap().live = image;
            file
        }
    }

    impl StorageBackend for CrashingFile {
        fn len(&self) -> io::Result<u64> {
            Ok(self.0.lock().unwrap().live.len() as u64)
        }

        fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
            let offset = offset as usize;
            Ok(self.0.lock().unwrap().live[offset..offset + len].to_vec())
        }

        fn set_len(&self, len: u64) -> io::Result<()> {
            self.0.lock().unwrap().live.resize(len as usize, 0);
            Ok(())
        }

        fn sync_data(&self, _eventual: bool) -> io::Result<()> {
            let disk = &mut *self.0.lock().unwrap();
            if disk.record {
                // Nothing since the last sync reached the disk, or only the
                // header did (neither the new length nor the other pages).
                let mut header_only = disk.durable.clone();
                header_only[..HEADER].copy_from_slice(&disk.live[..HEADER]);
                disk.crashes.push(disk.durable.clone());
                disk.crashes.push(header_only);
            }
            disk.durable = disk.live.clone();
            Ok(())
        }

        fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            let offset = offset as usize;
            self.0.lock().unwrap().live[offset..offset + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    fn insert(db: &Database, keys: std::ops::Range<u64>) {
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(TABLE).unwrap();
            for key in keys {
                table.insert(key, [7u8; 4000].as_slice()).unwrap();
            }
        }
        txn.commit().unwrap();
    }

    #[test]
    fn a_power_cut_while_the_file_grows_loses_nothing_committed() {
        let file = CrashingFile::default();
        let db = Builder::new()
            .create_with_backend(DurableGrowth(file.clone()))
            .unwrap();
        insert(&db, 0..10);
        let before = {
            let mut disk = file.0.lock().unwrap();
            disk.record = true;
            disk.live.len()
        };
        insert(&db, 10..600);
        let crashes = {
            let mut disk = file.0.lock().unwrap();
            disk.record = false;
            assert!(disk.live.len() > before, "the commit grew the file");
            std::mem::take(&mut disk.crashes)
        };

        let mut grown = 0;
        for image in crashes {
            grown += usize::from(image.len() > before);
            let db = Builder::new()
                .create_with_backend(CrashingFile::holding(image))
                .unwrap();
            let table = db.begin_read().unwrap().open_table(TABLE).unwrap();
            let rows = table.iter().unwrap().filter(|row| row.is_ok()).count();
            assert_eq!(rows, 10);
        }
        assert!(grown > 0, "no image was taken after the growth");
    }

    #[test]
    fn open_refuses_a_missing_or_empty_file_and_leaves_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.redb");
        assert!(open(&Builder::new(), &path).is_err());
        assert!(!path.exists());
        fs::write(&path, b"").unwrap();
        assert!(open(&Builder::new(), &path).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    }
}
