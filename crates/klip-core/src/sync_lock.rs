//! Cross-process synchronization gate shared by the desktop app and CLI.
//! The OS releases the advisory lock if its owner crashes. Do not unlink the
//! lock file: doing so would let another process lock a different inode.
use std::{
    fs::{File, OpenOptions},
    sync::Mutex,
};

use crate::{
    storage::{ClipStore, StorageError},
    sync::SyncError,
};

pub(crate) struct SyncLock {
    _file: File,
}

pub(crate) fn acquire(store: &Mutex<ClipStore>) -> Result<SyncLock, SyncError> {
    // Drop the SQLite mutex before blocking on another process's network cycle.
    let path = {
        let store = store
            .lock()
            .map_err(|_| SyncError::Worker("store lock poisoned".into()))?;
        store.data_dir().join("sync.lock")
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(StorageError::from)?;
    file.lock().map_err(StorageError::from)?;
    Ok(SyncLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc, thread, time::Duration};

    #[test]
    fn independent_store_handles_serialize_sync_without_holding_sqlite_mutex() {
        let dir = std::env::temp_dir().join(format!("klip-sync-lock-{}", ulid::Ulid::new()));
        let store = Mutex::new(ClipStore::open(&dir).unwrap());
        let guard = acquire(&store).unwrap();
        // Local capture can keep using the database during a network cycle.
        assert!(store.try_lock().is_ok());
        let other = Mutex::new(ClipStore::open(&dir).unwrap());
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                started_tx.send(()).unwrap();
                let _guard = acquire(&other).unwrap();
                acquired_tx.send(()).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(acquired_rx.recv_timeout(Duration::from_millis(60)).is_err());
            assert!(other.try_lock().is_ok());
            drop(guard);
            acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        });
        drop(other);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }
}
