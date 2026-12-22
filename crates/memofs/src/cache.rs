use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::{DirEntry, Metadata, ReadDir, VfsBackend};

/// What a cached view of a `Vfs` read so far.
///
/// Snapshotting asks for many files that usually don't exist, like the
/// `.meta.json` next to a script, and every question the operating system has to
/// answer is slow: on Windows, file system filters and antivirus software look
/// at each of them. One listing of a directory answers all of the questions
/// about what's in it.
#[derive(Default)]
pub(crate) struct Cache {
    /// Listings by path, or `None` for what can't be listed.
    dirs: RwLock<HashMap<PathBuf, Option<Arc<Listing>>>>,
    files: RwLock<HashMap<PathBuf, Arc<Vec<u8>>>>,
}

struct Listing {
    /// In the order the backend listed them.
    entries: Vec<ListedEntry>,
    indices: HashMap<OsString, usize>,

    /// The names in lowercase, since a file that is asked for with other
    /// capitals can still exist.
    lowercase_names: HashSet<OsString>,
    canonical_path: OnceLock<PathBuf>,
}

struct ListedEntry {
    path: PathBuf,

    /// `None` for links, whose targets the listing says nothing about.
    is_file: Option<bool>,
}

enum Lookup {
    /// The path has this entry in the listing of its parent.
    Found(Arc<Listing>, usize),
    Missing,

    /// The listing can't tell, so the backend has to.
    Unknown,
}

impl Listing {
    fn new(entries: Vec<DirEntry>) -> Self {
        let name_of = |entry: &DirEntry| entry.path.file_name().map(OsStr::to_owned);

        Self {
            indices: entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| Some((name_of(entry)?, index)))
                .collect(),
            lowercase_names: entries
                .iter()
                .filter_map(|entry| Some(name_of(entry)?.to_ascii_lowercase()))
                .collect(),
            entries: entries
                .into_iter()
                .map(|entry| ListedEntry {
                    path: entry.path,
                    is_file: entry.is_file,
                })
                .collect(),
            canonical_path: OnceLock::new(),
        }
    }
}

/// Whether a file with this name is sure to be listed by this name, apart from
/// its capitals. Windows also finds files by their short names, like
/// `PROGRA~1`, and ignores trailing dots and spaces, and some file systems treat
/// different ways to write a character as the same.
fn is_plain_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.is_ascii() && !name.contains('~') && !name.ends_with('.') && !name.ends_with(' ')
    })
}

fn not_found<T>(path: &Path) -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("path {} not found", path.display()),
    ))
}

impl Cache {
    pub fn clear(&self) {
        self.dirs.write().unwrap().clear();
        self.files.write().unwrap().clear();
    }

    pub fn read(&self, backend: &dyn VfsBackend, path: &Path) -> io::Result<Arc<Vec<u8>>> {
        if let Some(contents) = self.files.read().unwrap().get(path) {
            return Ok(Arc::clone(contents));
        }

        if let Lookup::Missing = self.look_up(backend, path) {
            return not_found(path);
        }

        let contents = Arc::new(backend.read(path)?);
        self.files
            .write()
            .unwrap()
            .insert(path.to_path_buf(), Arc::clone(&contents));

        Ok(contents)
    }

    pub fn read_dir(&self, backend: &dyn VfsBackend, path: &Path) -> io::Result<ReadDir> {
        // If it can't be listed, asking again gives the reason.
        let Some(listing) = self.list(backend, path) else {
            return backend.read_dir(path);
        };

        let mut index = 0;
        Ok(ReadDir {
            inner: Box::new(std::iter::from_fn(move || {
                let entry = listing.entries.get(index)?;
                index += 1;

                Some(Ok(DirEntry {
                    path: entry.path.clone(),
                    is_file: entry.is_file,
                }))
            })),
        })
    }

    pub fn metadata(&self, backend: &dyn VfsBackend, path: &Path) -> io::Result<Metadata> {
        match self.look_up(backend, path) {
            Lookup::Found(listing, index) => match listing.entries[index].is_file {
                Some(is_file) => Ok(Metadata { is_file }),
                None => backend.metadata(path),
            },
            Lookup::Missing => not_found(path),
            Lookup::Unknown => backend.metadata(path),
        }
    }

    pub fn canonicalize(&self, backend: &dyn VfsBackend, path: &Path) -> io::Result<PathBuf> {
        // A directory that was listed already knows its own path.
        let known = self.dirs.read().unwrap().get(path).cloned().flatten();
        if let Some(listing) = known {
            return self.canonicalize_listed(backend, path, &listing);
        }

        match self.look_up(backend, path) {
            Lookup::Found(listing, index) if listing.entries[index].is_file.is_some() => {
                // `look_up` only finds paths that have both.
                let (parent, name) = (path.parent().unwrap(), path.file_name().unwrap());
                Ok(self
                    .canonicalize_listed(backend, parent, &listing)?
                    .join(name))
            }
            Lookup::Missing => not_found(path),
            _ => backend.canonicalize(path),
        }
    }

    /// The canonical path of a directory that was listed. The first directory of
    /// a tree asks the backend, and the ones in it build on that.
    fn canonicalize_listed(
        &self,
        backend: &dyn VfsBackend,
        path: &Path,
        listing: &Listing,
    ) -> io::Result<PathBuf> {
        if let Some(canonical) = listing.canonical_path.get() {
            return Ok(canonical.clone());
        }

        let parent = path
            .parent()
            .and_then(|parent| self.dirs.read().unwrap().get(parent).cloned().flatten());
        let from_parent = match (&parent, path.file_name()) {
            (Some(parent), Some(name)) => parent
                .indices
                .get(name)
                .filter(|&&index| parent.entries[index].is_file.is_some())
                .and_then(|_| Some(parent.canonical_path.get()?.join(name))),
            _ => None,
        };

        let canonical = match from_parent {
            Some(canonical) => canonical,
            None => backend.canonicalize(path)?,
        };

        Ok(listing.canonical_path.get_or_init(|| canonical).clone())
    }

    fn look_up(&self, backend: &dyn VfsBackend, path: &Path) -> Lookup {
        // A path that ends in `..` has no name.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Lookup::Unknown;
        };
        let Some(listing) = self.list(backend, parent) else {
            return Lookup::Unknown;
        };

        if let Some(&index) = listing.indices.get(name) {
            Lookup::Found(listing, index)
        } else if is_plain_name(name)
            && !listing.lowercase_names.contains(&name.to_ascii_lowercase())
        {
            Lookup::Missing
        } else {
            Lookup::Unknown
        }
    }

    fn list(&self, backend: &dyn VfsBackend, path: &Path) -> Option<Arc<Listing>> {
        if let Some(listing) = self.dirs.read().unwrap().get(path) {
            return listing.clone();
        }

        let listing = backend
            .read_dir(path)
            .and_then(|entries| entries.collect::<io::Result<Vec<_>>>())
            .ok()
            .map(|entries| Arc::new(Listing::new(entries)));

        // Another thread can have listed it in the meantime.
        self.dirs
            .write()
            .unwrap()
            .entry(path.to_path_buf())
            .or_insert(listing)
            .clone()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{InMemoryFs, StdBackend, Vfs, VfsSnapshot};

    fn not_found_kind<T>(result: io::Result<T>) -> bool {
        result.is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    }

    #[test]
    fn answers_like_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::create_dir_all(dir.path().join("a/b")).unwrap();
        fs_err::write(dir.path().join("a/b/file.txt"), "hello").unwrap();

        let vfs = Vfs::new(StdBackend::new().unwrap());
        let cached = vfs.cached();
        let list = |vfs: &Vfs, path: &Path| -> Vec<PathBuf> {
            vfs.read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path().to_path_buf())
                .collect()
        };

        for path in ["a", "a/b", "a/b/file.txt", "a/b/../b/file.txt", "a/b/.."] {
            let path = dir.path().join(path);
            assert_eq!(
                cached.metadata(&path).unwrap().is_file(),
                vfs.metadata(&path).unwrap().is_file(),
                "{path:?}"
            );
            assert_eq!(
                cached.canonicalize(&path).unwrap(),
                vfs.canonicalize(&path).unwrap(),
                "{path:?}"
            );
        }

        for path in ["a", "a/b"] {
            let path = dir.path().join(path);
            assert_eq!(list(&cached, &path), list(&vfs, &path));
        }

        for path in ["missing", "a/b/missing.txt", "missing/file.txt"] {
            let path = dir.path().join(path);
            assert!(not_found_kind(cached.metadata(&path)), "{:?}", path);
            assert!(not_found_kind(cached.read(&path)), "{:?}", path);
            assert!(not_found_kind(cached.canonicalize(&path)), "{:?}", path);
            assert!(not_found_kind(cached.read_dir(&path)), "{:?}", path);
        }
        assert!(cached.read_dir(dir.path().join("a/b/file.txt")).is_err());
    }

    /// Whether a file can be found with other capitals is up to the file
    /// system, so a listing can't rule it out.
    #[test]
    fn leaves_capitals_to_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(dir.path().join("File.txt"), "hello").unwrap();

        let vfs = Vfs::new(StdBackend::new().unwrap());
        let cached = vfs.cached();
        let path = dir.path().join("file.txt");

        assert_eq!(cached.read(&path).is_ok(), vfs.read(&path).is_ok());
        assert_eq!(cached.metadata(&path).is_ok(), vfs.metadata(&path).is_ok());
        assert_eq!(
            cached.canonicalize(&path).ok(),
            vfs.canonicalize(&path).ok()
        );
    }

    #[test]
    #[cfg(unix)]
    fn follows_links() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::create_dir(dir.path().join("target")).unwrap();
        fs_err::write(dir.path().join("target/file.txt"), "hello").unwrap();
        std::os::unix::fs::symlink(dir.path().join("target"), dir.path().join("link")).unwrap();

        let vfs = Vfs::new(StdBackend::new().unwrap());
        let cached = vfs.cached();
        let link = dir.path().join("link");

        assert!(cached.metadata(&link).unwrap().is_dir());
        cached.read_dir(&link).unwrap();
        assert_eq!(
            cached.canonicalize(link.join("file.txt")).unwrap(),
            vfs.canonicalize(link.join("file.txt")).unwrap()
        );
    }

    #[test]
    fn reads_once_until_something_is_written() {
        let mut imfs = InMemoryFs::new();
        imfs.load_snapshot(
            "/dir",
            VfsSnapshot::dir([("file.txt", VfsSnapshot::file("old"))]),
        )
        .unwrap();

        let vfs = Vfs::new(imfs.clone());
        let cached = vfs.cached();
        let read = |vfs: &Vfs| vfs.read_to_string("/dir/file.txt").unwrap().to_string();

        assert_eq!(read(&cached), "old");
        imfs.load_snapshot("/dir/file.txt", VfsSnapshot::file("new"))
            .unwrap();
        assert_eq!(read(&cached), "old");
        assert_eq!(read(&vfs), "new");
        assert_eq!(read(&vfs.cached()), "new");

        cached.write("/dir/other.txt", "other").unwrap();
        assert_eq!(read(&cached), "new");
        assert!(cached.metadata("/dir/other.txt").unwrap().is_file());
    }
}
