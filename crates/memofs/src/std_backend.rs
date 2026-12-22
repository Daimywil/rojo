use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    io,
};

use crossbeam_channel::{Receiver, Sender};
use notify::{watcher, DebouncedEvent, RecommendedWatcher, RecursiveMode, Watcher};

use crate::{DirEntry, Metadata, ReadDir, VfsBackend, VfsEvent};

/// `VfsBackend` that uses `std::fs` and the `notify` crate.
pub struct StdBackend {
    watcher: Mutex<PathWatcher>,
    watcher_sender: Sender<VfsEvent>,
    watcher_receiver: Receiver<VfsEvent>,
}

struct PathWatcher {
    inner: RecommendedWatcher,

    /// What is watched, and which directory that was. Files have none, since
    /// they're watched through the directory they're in.
    watches: HashMap<PathBuf, Option<DirectoryId>>,

    /// Directories that were watched until they were deleted.
    gone: HashSet<PathBuf>,
}

/// Tells a directory apart from another one that later has the same path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirectoryId {
    device: u64,
    index: u64,
}

#[cfg(windows)]
fn directory_id(path: &Path) -> io::Result<DirectoryId> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    let information = winapi_util::file::information(&handle)?;

    Ok(DirectoryId {
        device: information.volume_serial_number(),
        index: information.file_index(),
    })
}

#[cfg(unix)]
fn directory_id(path: &Path) -> io::Result<DirectoryId> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path)?;

    Ok(DirectoryId {
        device: metadata.dev(),
        index: metadata.ino(),
    })
}

impl PathWatcher {
    fn watch(&mut self, path: &Path) -> io::Result<()> {
        // Looked up first: if the directory is replaced in the meantime, the
        // next check sees another one.
        let id = if path.is_dir() {
            directory_id(path).ok()
        } else {
            None
        };

        self.inner
            .watch(path, RecursiveMode::Recursive)
            .map_err(io::Error::other)?;
        self.watches.insert(path.to_path_buf(), id);

        Ok(())
    }
}

impl StdBackend {
    pub fn new() -> io::Result<StdBackend> {
        let (notify_tx, notify_rx) = mpsc::channel();
        let watcher = watcher(notify_tx, Duration::from_millis(50)).map_err(io::Error::other)?;

        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher_sender = tx.clone();

        thread::spawn(move || {
            for event in notify_rx {
                match event {
                    DebouncedEvent::Create(path) => {
                        tx.send(VfsEvent::Create(path))?;
                    }
                    DebouncedEvent::Write(path) => {
                        tx.send(VfsEvent::Write(path))?;
                    }
                    DebouncedEvent::Remove(path) => {
                        tx.send(VfsEvent::Remove(path))?;
                    }
                    DebouncedEvent::Rename(from, to) => {
                        tx.send(VfsEvent::Remove(from))?;
                        tx.send(VfsEvent::Create(to))?;
                    }
                    DebouncedEvent::Rescan | DebouncedEvent::Error(..) => {
                        tx.send(VfsEvent::Rescan)?;
                    }
                    _ => {}
                }
            }

            Result::<(), crossbeam_channel::SendError<VfsEvent>>::Ok(())
        });

        Ok(Self {
            watcher: Mutex::new(PathWatcher {
                inner: watcher,
                watches: HashMap::new(),
                gone: HashSet::new(),
            }),
            watcher_sender,
            watcher_receiver: rx,
        })
    }
}

impl VfsBackend for StdBackend {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs_err::read(path)
    }

    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        fs_err::write(path, data)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        std::fs::exists(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<ReadDir> {
        let entries: Result<Vec<_>, _> = fs_err::read_dir(path)?.collect();
        let mut entries = entries?;

        entries.sort_by_cached_key(|entry| entry.file_name());

        let inner = entries.into_iter().map(|entry| {
            // Listing a directory already says what its entries are, except for
            // what links lead to.
            let is_file = entry
                .file_type()
                .ok()
                .filter(|file_type| !file_type.is_symlink())
                .map(|file_type| file_type.is_file());

            Ok(DirEntry {
                path: entry.path(),
                is_file,
            })
        });

        Ok(ReadDir {
            inner: Box::new(inner),
        })
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs_err::create_dir(path)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs_err::create_dir_all(path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs_err::remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        fs_err::remove_dir_all(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        let inner = fs_err::metadata(path)?;

        Ok(Metadata {
            is_file: inner.is_file(),
        })
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        dunce::canonicalize(path)
    }

    fn event_receiver(&self) -> crossbeam_channel::Receiver<VfsEvent> {
        self.watcher_receiver.clone()
    }

    fn watch(&self, path: &Path) -> io::Result<()> {
        let mut watcher = self.watcher.lock().unwrap();

        if path
            .ancestors()
            .any(|ancestor| watcher.watches.contains_key(ancestor))
        {
            Ok(())
        } else {
            watcher.watch(path)
        }
    }

    fn unwatch(&self, path: &Path) -> io::Result<()> {
        let mut watcher = self.watcher.lock().unwrap();
        if let Some(Some(_)) = watcher.watches.remove(path) {
            watcher.gone.insert(path.to_path_buf());
        }
        watcher.inner.unwatch(path).map_err(io::Error::other)
    }

    fn check_watches(&self) {
        let mut watcher = self.watcher.lock().unwrap();
        let mut events = Vec::new();

        let directories: Vec<(PathBuf, DirectoryId)> = watcher
            .watches
            .iter()
            .filter_map(|(path, id)| Some((path.clone(), (*id)?)))
            .collect();
        for (path, id) in directories {
            let is_gone = match directory_id(&path) {
                Ok(current) if current == id => continue,
                Ok(_) => false,
                // Windows denies access to a directory that is being deleted
                // until every handle to it is closed, and the watch has one.
                Err(err) => {
                    if !matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) {
                        continue;
                    }
                    true
                }
            };

            let _ = watcher.inner.unwatch(&path);
            watcher.watches.remove(&path);
            watcher.gone.insert(path.clone());
            if is_gone {
                events.push(VfsEvent::Remove(path));
            }
        }

        let gone: Vec<PathBuf> = watcher.gone.iter().cloned().collect();
        for path in gone {
            if !path.is_dir() {
                continue;
            }

            // It has to be watched before its contents are read, or changes in
            // between would go unnoticed.
            if watcher.watches.contains_key(&path) || watcher.watch(&path).is_ok() {
                watcher.gone.remove(&path);
                events.push(VfsEvent::Create(path));
            }
        }

        drop(watcher);
        for event in events {
            // Without a receiver, nobody is waiting for events.
            let _ = self.watcher_sender.send(event);
        }
    }
}
