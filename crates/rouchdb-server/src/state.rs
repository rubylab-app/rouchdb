use std::sync::Arc;

use rouchdb::Database;
use rouchdb_core::error::RouchError;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use crate::auth::Auth;
use crate::error::AppError;
use crate::tasks::ActiveTasks;

/// Whether the served database exists, and which one it is.
///
/// Requests hold its read lock while they use the database (see
/// [`AppState::open_db`]), and `PUT /{db}` and `DELETE /{db}` change it under
/// the write lock, so a request never sees two databases.
pub struct Lifecycle {
    /// True from startup until a `DELETE /{db}`, and again after a
    /// `PUT /{db}`.
    pub exists: bool,
    /// Changes on every successful `DELETE /{db}`.
    pub generation: u64,
}

/// Permission to use the database: it is not deleted while this is held.
pub type OpenDb = OwnedRwLockReadGuard<Lifecycle>;

/// Shared application state for all route handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
    pub db_name: String,
    /// Present when admin credentials are configured (authentication enabled).
    pub auth: Option<Arc<Auth>>,
    /// Bumped after every request that may have written, to wake up
    /// longpoll / continuous `_changes` feeds.
    pub writes: Arc<tokio::sync::watch::Sender<u64>>,
    /// Only covers requests: code that uses the same [`Database`] directly
    /// is not kept apart from a `DELETE /{db}`.
    pub lifecycle: Arc<RwLock<Lifecycle>>,
    pub(crate) tasks: ActiveTasks,
}

impl AppState {
    pub fn new(db: Arc<Database>, db_name: String, auth: Option<Arc<Auth>>) -> Self {
        Self {
            db,
            db_name,
            auth,
            writes: Arc::new(tokio::sync::watch::Sender::new(0)),
            lifecycle: Arc::new(RwLock::new(Lifecycle {
                exists: true,
                generation: 0,
            })),
            tasks: ActiveTasks::default(),
        }
    }

    /// The uuid reported by `GET /` and `GET /{db}`: 32 hex digits (like
    /// CouchDB's), the MD5 of the served database's persistent identity
    /// ([`Adapter::id`](rouchdb_core::adapter::Adapter::id)).
    ///
    /// HTTP clients identify a database by this uuid plus its name (the
    /// replication checkpoints of `rouchdb-adapter-http` and PouchDB), so it
    /// must differ between servers: for a redb file it is stable across
    /// restarts and differs between files (and for a copy of a file), and
    /// like the identity it changes when `DELETE /{db}` destroys the
    /// database.
    pub async fn uuid(&self) -> Result<String, AppError> {
        use md5::{Digest, Md5};
        let id = self.db.adapter().id().await?;
        Ok(format!("{:x}", Md5::digest(id.as_bytes())))
    }

    /// Check that `db` names the served database and that it exists, as the
    /// first step of every database-level route.
    ///
    /// Keep the guard until the request has finished using the database
    /// (`let _open = ...`), and take only one per request: the lock is fair,
    /// so a second one would wait forever behind a `DELETE /{db}` that waits
    /// for the first.
    pub async fn open_db(&self, db: &str) -> Result<OpenDb, AppError> {
        if db != self.db_name {
            return Err(db_not_found());
        }
        let lifecycle = self.lifecycle.clone().read_owned().await;
        if !lifecycle.exists {
            return Err(db_not_found());
        }
        Ok(lifecycle)
    }

    /// Like [`open_db`](Self::open_db), for work that lets the database go
    /// while it waits: `None` if it was deleted, even if there is a new one.
    pub(crate) async fn reopen_db(&self, generation: u64) -> Option<OpenDb> {
        let lifecycle = self.lifecycle.clone().read_owned().await;
        (lifecycle.exists && lifecycle.generation == generation).then_some(lifecycle)
    }

    /// Wake up the feeds that wait for a write.
    pub(crate) fn notify_feeds(&self) {
        self.writes.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// CouchDB's answer for a database that does not exist.
pub fn db_not_found() -> AppError {
    AppError(RouchError::NotFound("Database does not exist.".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reopen_db_tells_a_recreated_database_apart() {
        let state = AppState::new(Arc::new(Database::memory("db")), "db".into(), None);
        let generation = state.open_db("db").await.ok().unwrap().generation;
        assert!(state.reopen_db(generation).await.is_some());
        *state.lifecycle.write().await = Lifecycle {
            exists: false,
            generation: generation + 1,
        };
        assert!(state.open_db("db").await.is_err());
        assert!(state.reopen_db(generation).await.is_none());
        assert!(state.reopen_db(generation + 1).await.is_none());
        state.lifecycle.write().await.exists = true;
        assert!(state.reopen_db(generation).await.is_none());
        assert!(state.reopen_db(generation + 1).await.is_some());
    }
}
