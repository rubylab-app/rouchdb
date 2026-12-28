//! Reading the files of rouchdb 0.5 and earlier, whose format (written by
//! redb 2) redb 4 refuses.
//!
//! redb 2 is only kept for this. It writes to every file it opens, at least
//! its header, so it gets a view of the file whose changes stay in memory:
//! nothing here can modify the file.

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rouchdb_core::error::{Result, RouchError};

use crate::durable_file::{CREATING, REDB_MAGIC, is_unfinished, unfinished_message};

const BLOCK: u64 = 4096;

/// Where redb keeps the format version of each of its two commit slots, and
/// the version redb 4 writes.
const VERSION_OFFSETS: [usize; 2] = [64, 192];
const CURRENT_VERSION: u8 = 3;

fn read_start(file: &mut File) -> io::Result<Vec<u8>> {
    let mut start = Vec::new();
    file.take(256).read_to_end(&mut start)?;
    Ok(start)
}

fn is_current(start: &[u8]) -> bool {
    VERSION_OFFSETS
        .iter()
        .all(|offset| start.get(*offset) == Some(&CURRENT_VERSION))
}

/// A file written with redb 2, locked against every other program and never
/// written to.
pub(crate) struct OldFile {
    pub(crate) db: redb2::Database,
    file: Arc<Mutex<File>>,
}

impl OldFile {
    /// Open the file at `path`, which redb 4 refused.
    pub(crate) fn open(path: &Path, cache_bytes: usize) -> Result<Self> {
        // Not to write to it: some file systems need it for the lock.
        let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(RouchError::DatabaseError(
                    "Database already open. Cannot acquire lock.".into(),
                ));
            }
            // As redb: such a file system cannot protect the file.
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }

        let len = file.metadata()?.len();
        let start = read_start(&mut file)?;
        if is_unfinished(len, &start[..start.len().min(CREATING.len())]) {
            return Err(RouchError::DatabaseError(unfinished_message(path)));
        }
        // Another process may have converted the file before this one got the
        // lock, which is then on a file that has lost its name: converting it
        // again would undo what was written since. (Windows does not let
        // another handle read a locked file: then it is this one.)
        let named = File::open(path).and_then(|mut file| read_start(&mut file));
        if !start.starts_with(&REDB_MAGIC)
            || is_current(&start)
            || named.is_ok_and(|start| is_current(&start))
        {
            return Err(RouchError::DatabaseError(format!(
                "{}: the file changed while it was being opened; try again",
                path.display()
            )));
        }

        let file = Arc::new(Mutex::new(file));
        let view = View {
            file: file.clone(),
            changes: Mutex::new(Changes {
                len,
                file_len: len,
                blocks: BTreeMap::new(),
            }),
        };
        let db = db_err!(
            redb2::Builder::new()
                .set_cache_size(cache_bytes)
                .create_with_backend(view)
        )?;
        Ok(Self { db, file })
    }

    /// Copy the file, byte for byte, to `dest` (an empty file) and compare
    /// the copy with it.
    pub(crate) fn copy_to(&self, dest: &Path) -> io::Result<()> {
        // Through the locked handle: Windows refuses any other one.
        let mut source = lock(&self.file);
        source.seek(SeekFrom::Start(0))?;
        let mut copy = fs::OpenOptions::new().read(true).write(true).open(dest)?;
        io::copy(&mut *source, &mut copy)?;
        copy.sync_all()?;

        source.seek(SeekFrom::Start(0))?;
        copy.seek(SeekFrom::Start(0))?;
        let (mut a, mut b) = (Vec::new(), Vec::new());
        loop {
            a.clear();
            b.clear();
            Read::by_ref(&mut *source)
                .take(1 << 20)
                .read_to_end(&mut a)?;
            Read::by_ref(&mut copy).take(1 << 20).read_to_end(&mut b)?;
            if a != b {
                return Err(io::Error::other("the copy differs from the file"));
            }
            if a.is_empty() {
                return Ok(());
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The file as redb 2 sees it: what it writes is kept in memory. That is its
/// header and, for a file that was not closed cleanly, its bookkeeping.
#[derive(Debug)]
struct View {
    file: Arc<Mutex<File>>,
    changes: Mutex<Changes>,
}

#[derive(Debug)]
struct Changes {
    len: u64,
    /// How much of the file is still visible: anything beyond is zeros.
    file_len: u64,
    /// The blocks written to, by number.
    blocks: BTreeMap<u64, Vec<u8>>,
}

impl View {
    /// Read from the file, as if zeros followed its visible part.
    fn read_file(&self, changes: &Changes, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let visible = changes.file_len.saturating_sub(offset);
        let visible = visible.min(out.len() as u64) as usize;
        let (from_file, zeros) = out.split_at_mut(visible);
        zeros.fill(0);
        if from_file.is_empty() {
            return Ok(());
        }
        let mut file = lock(&self.file);
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(from_file)
    }

    /// The block `number`, copied from the file the first time.
    fn block<'a>(&self, changes: &'a mut Changes, number: u64) -> io::Result<&'a mut Vec<u8>> {
        if !changes.blocks.contains_key(&number) {
            let mut block = vec![0; BLOCK as usize];
            self.read_file(changes, number * BLOCK, &mut block)?;
            changes.blocks.insert(number, block);
        }
        Ok(changes.blocks.entry(number).or_default())
    }
}

/// The parts of `len` bytes at `offset`, by block: the block, where the part
/// starts in it, and where it lies in the buffer.
fn parts(offset: u64, len: usize) -> impl Iterator<Item = (u64, usize, std::ops::Range<usize>)> {
    let end = offset + len as u64;
    (offset / BLOCK..end.div_ceil(BLOCK)).map(move |number| {
        let from = offset.max(number * BLOCK);
        let to = end.min((number + 1) * BLOCK);
        let range = (from - offset) as usize..(to - offset) as usize;
        (number, (from % BLOCK) as usize, range)
    })
}

impl redb2::StorageBackend for View {
    fn len(&self) -> io::Result<u64> {
        Ok(lock(&self.changes).len)
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let changes = lock(&self.changes);
        if offset + len as u64 > changes.len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut out = vec![0; len];
        self.read_file(&changes, offset, &mut out)?;
        for (number, start, range) in parts(offset, len) {
            if let Some(block) = changes.blocks.get(&number) {
                let part = &block[start..start + range.len()];
                out[range].copy_from_slice(part);
            }
        }
        Ok(out)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut changes = lock(&self.changes);
        if len < changes.len {
            // What is cut off reads as zeros if the length grows again.
            changes.blocks.retain(|number, _| number * BLOCK < len);
            if let Some(block) = changes.blocks.get_mut(&(len / BLOCK)) {
                block[(len % BLOCK) as usize..].fill(0);
            }
            changes.file_len = changes.file_len.min(len);
        }
        changes.len = len;
        Ok(())
    }

    fn sync_data(&self, _eventual: bool) -> io::Result<()> {
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut changes = lock(&self.changes);
        for (number, start, range) in parts(offset, data.len()) {
            let block = self.block(&mut changes, number)?;
            block[start..start + range.len()].copy_from_slice(&data[range]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use redb2::StorageBackend;

    use super::*;

    /// The view behaves like a file, and the file never changes.
    #[test]
    fn the_view_reads_like_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let contents: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8 + 1).collect();
        let path = dir.path().join("f");
        fs::write(&path, &contents).unwrap();
        let len = contents.len() as u64;
        let view = View {
            file: Arc::new(Mutex::new(File::open(&path).unwrap())),
            changes: Mutex::new(Changes {
                len,
                file_len: len,
                blocks: BTreeMap::new(),
            }),
        };
        let mut model = contents.clone();
        let check = |model: &[u8]| {
            assert_eq!(view.len().unwrap(), model.len() as u64);
            assert_eq!(view.read(0, model.len()).unwrap(), model);
            let from = model.len() / 3;
            assert_eq!(view.read(from as u64, 10).unwrap(), model[from..from + 10]);
            assert!(view.read(model.len() as u64 - 1, 2).is_err());
        };
        check(&model);
        for (offset, size) in [(0, 5), (4090, 12), (4096, 4096), (100, 9000)] {
            view.write(offset, &vec![0xEE; size]).unwrap();
            model[offset as usize..offset as usize + size].fill(0xEE);
            check(&model);
        }
        for size in [9500, 5000, 20_000, 8192, 12_288, 50, 9000] {
            view.set_len(size as u64).unwrap();
            model.resize(size, 0);
            check(&model);
        }
        assert_eq!(fs::read(&path).unwrap(), contents);
    }
}
