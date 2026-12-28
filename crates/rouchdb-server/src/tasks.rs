//! The long-running work that `GET /_active_tasks` reports. The server only
//! has one kind: compactions.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

struct Task {
    database: String,
    /// Unix time, in seconds.
    started_on: u64,
}

#[derive(Default)]
struct Registry {
    last_id: u64,
    running: BTreeMap<u64, Task>,
}

/// The tasks that are running now.
#[derive(Clone, Default)]
pub(crate) struct ActiveTasks(Arc<Mutex<Registry>>);

impl ActiveTasks {
    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// List a compaction until the guard is dropped.
    pub(crate) fn start_compaction(&self, database: &str) -> TaskGuard {
        let started_on = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let mut registry = self.registry();
        registry.last_id += 1;
        let id = registry.last_id;
        let task = Task {
            database: database.to_string(),
            started_on,
        };
        registry.running.insert(id, task);
        TaskGuard {
            tasks: self.clone(),
            id,
        }
    }

    pub(crate) fn compact_running(&self) -> bool {
        !self.registry().running.is_empty()
    }

    /// The tasks as CouchDB lists them. There are no progress fields:
    /// adapters do not report the progress of a compaction. `pid` is made
    /// up, but Fauxton needs one.
    pub(crate) fn list(&self) -> Vec<serde_json::Value> {
        self.registry()
            .running
            .iter()
            .map(|(id, task)| {
                serde_json::json!({
                    "node": "nonode@nohost",
                    "pid": format!("<0.{id}.0>"),
                    "type": "database_compaction",
                    "database": task.database,
                    "started_on": task.started_on,
                    "updated_on": task.started_on,
                })
            })
            .collect()
    }
}

/// Removes its task when dropped, however the work ended.
pub(crate) struct TaskGuard {
    tasks: ActiveTasks,
    id: u64,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.tasks.registry().running.remove(&self.id);
    }
}
