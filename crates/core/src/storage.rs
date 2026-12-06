//! File storage for librqbit that opens files only while they are used.
//!
//! librqbit's own filesystem storage keeps one read+write handle per torrent
//! file for the whole lifetime of the torrent. On Windows that write handle
//! makes archivers and Explorer's zip viewer fail with "the file is in use"
//! even after the download has finished and the torrent only seeds.
//!
//! This backend follows what libtorrent and Transmission do instead:
//!
//! * files are opened on demand and cached in a bounded LRU,
//! * reads use read-only handles (a read-only handle does not conflict with an
//!   archiver that opens the same file and denies other writers),
//! * a finished torrent releases its write handles, so the downloaded file can
//!   be opened, renamed or deleted while seeding continues,
//! * a paused or queued torrent releases every handle.
//!
//! The engine owns the storage object and offers no API to close files, so the
//! registry keeps a weak reference to each torrent's state: the downloader
//! calls [`StorageRegistry::release_writers`] / [`StorageRegistry::release_all`]
//! when a torrent completes, pauses or leaves the queue.

use std::collections::HashMap;
use std::io::IoSlice;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::{fs::File, fs::OpenOptions};

use anyhow::{Context, bail};
use librqbit::storage::filesystem::{FilesystemStorageFactory, OurFileExt};
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrentShared, TorrentMetadata};

/// How many files one torrent may keep open at once.
///
/// Same order as Transmission's cache (32) and below libtorrent's default
/// file pool (40): enough to keep seeding smooth, small enough that a torrent
/// with thousands of files does not hold thousands of handles.
const MAX_OPEN_FILES: usize = 32;

/// Raw info-hash bytes, the key used by the registry.
pub(crate) type InfoHash = [u8; 20];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Remembers where each torrent writes and which live storage it uses.
#[derive(Debug, Default)]
pub(crate) struct StorageRegistry {
    folders: Mutex<HashMap<InfoHash, PathBuf>>,
    storages: Mutex<HashMap<InfoHash, Weak<StorageState>>>,
}

impl StorageRegistry {
    /// Builds a registry from librqbit's session database.
    ///
    /// The engine restores torrents from `<data-dir>/session/session.json`
    /// before the downloader can register them, and a storage backend gets no
    /// access to the torrent's output folder. The file is written atomically
    /// by the engine and holds exactly the two fields needed here: `info_hash`
    /// and `output_folder`. A missing or unreadable database only means the
    /// affected torrent falls back to the engine's own storage.
    pub fn from_session_file(path: &Path) -> Self {
        Self {
            folders: Mutex::new(read_folders(path)),
            storages: Mutex::new(HashMap::new()),
        }
    }

    /// Remembers the folder a torrent is about to be written to.
    pub fn set_folder(&self, hash: InfoHash, folder: PathBuf) {
        lock(&self.folders).insert(hash, folder);
    }

    fn folder(&self, hash: &InfoHash) -> Option<PathBuf> {
        lock(&self.folders).get(hash).cloned()
    }

    fn attach(&self, hash: InfoHash, state: &Arc<StorageState>) {
        lock(&self.storages).insert(hash, Arc::downgrade(state));
    }

    /// Closes the write handles of a torrent, keeping read-only ones.
    ///
    /// Called when a torrent finishes: seeding only reads, so the file is no
    /// longer locked against other programs.
    pub fn release_writers(&self, hash: InfoHash) {
        if let Some(state) = self.storage(hash) {
            state.close(true);
        }
    }

    /// Closes every cached handle of a torrent.
    ///
    /// Called when the queue pauses a torrent. If an operation is still in
    /// flight it keeps its own reference and finishes normally; the handle is
    /// released as soon as that operation returns.
    pub fn release_all(&self, hash: InfoHash) {
        if let Some(state) = self.storage(hash) {
            state.close(false);
        }
    }

    /// Forgets a removed torrent's storage so a later re-add starts clean.
    pub fn forget(&self, hash: InfoHash) {
        lock(&self.storages).remove(&hash);
    }

    fn storage(&self, hash: InfoHash) -> Option<Arc<StorageState>> {
        lock(&self.storages).get(&hash).and_then(Weak::upgrade)
    }
}

/// The engine's session database, narrowed to the fields this module needs.
#[derive(serde::Deserialize)]
struct SessionDb {
    #[serde(default)]
    torrents: HashMap<String, SessionEntry>,
}

#[derive(serde::Deserialize)]
struct SessionEntry {
    #[serde(default)]
    info_hash: String,
    #[serde(default)]
    output_folder: Option<PathBuf>,
}

fn read_folders(path: &Path) -> HashMap<InfoHash, PathBuf> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    let Ok(db) = serde_json::from_slice::<SessionDb>(&bytes) else {
        return HashMap::new();
    };
    db.torrents
        .into_values()
        .filter_map(|entry| Some((parse_info_hash(&entry.info_hash)?, entry.output_folder?)))
        .collect()
}

fn parse_info_hash(value: &str) -> Option<InfoHash> {
    if value.len() != 40 {
        return None;
    }
    let mut hash = [0u8; 20];
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(value.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(hash)
}

/// Builds one storage per torrent, sharing the registry with the downloader.
#[derive(Debug, Clone)]
pub(crate) struct BrickmanStorageFactory {
    registry: Arc<StorageRegistry>,
}

impl BrickmanStorageFactory {
    pub fn new(registry: Arc<StorageRegistry>) -> Self {
        Self { registry }
    }
}

impl StorageFactory for BrickmanStorageFactory {
    type Storage = BrickmanStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        let hash = shared.info_hash.0;
        let Some(folder) = self.registry.folder(&hash) else {
            // A torrent the registry does not know about (an unparseable or
            // edited session database) still has to work: hand it to the
            // engine's own storage instead of failing the whole torrent.
            let inner = FilesystemStorageFactory::default().create(shared, metadata)?;
            return Ok(BrickmanStorage {
                backing: Backing::Inner(Box::new(inner)),
            });
        };

        let state = Arc::new(StorageState::new(folder, &metadata.file_infos));
        self.registry.attach(hash, &state);
        Ok(BrickmanStorage {
            backing: Backing::Lazy(state),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }

    /// The engine's JSON persistence refuses to store torrents whose storage
    /// factory is not the filesystem one (`is_type_id` check in
    /// `session_persistence/json.rs`). This backend *is* a filesystem storage,
    /// so it reports itself as such.
    fn is_type_id(&self, type_id: std::any::TypeId) -> bool {
        type_id == std::any::TypeId::of::<Self>()
            || type_id == std::any::TypeId::of::<FilesystemStorageFactory>()
    }
}

/// The storage handle librqbit owns for one torrent.
pub(crate) struct BrickmanStorage {
    backing: Backing,
}

enum Backing {
    /// Files open on demand through [`StorageState`].
    Lazy(Arc<StorageState>),
    /// The engine's own storage, used when the folder is unknown.
    Inner(Box<dyn TorrentStorage>),
}

impl std::fmt::Debug for BrickmanStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.backing {
            Backing::Lazy(state) => f
                .debug_struct("BrickmanStorage")
                .field("base", &state.base)
                .finish_non_exhaustive(),
            Backing::Inner(_) => f
                .debug_struct("BrickmanStorage")
                .field("backing", &"engine filesystem storage")
                .finish(),
        }
    }
}

/// Per-torrent file table and open-handle cache, shared between the storage
/// handle the engine owns and the registry used to release handles.
#[derive(Debug)]
struct StorageState {
    base: PathBuf,
    files: Vec<FileSlot>,
    cache: Mutex<OpenFiles>,
}

#[derive(Debug)]
struct FileSlot {
    path: PathBuf,
    padding: bool,
}

#[derive(Debug, Default)]
struct OpenFiles {
    entries: HashMap<usize, OpenFile>,
    clock: u64,
}

#[derive(Debug)]
struct OpenFile {
    handle: Arc<Mutex<File>>,
    writable: bool,
    used: u64,
}

impl StorageState {
    fn new(base: PathBuf, file_infos: &[librqbit::file_info::FileInfo]) -> Self {
        let files = file_infos
            .iter()
            .map(|info| FileSlot {
                path: info.relative_filename.clone(),
                padding: info.attrs.padding,
            })
            .collect();
        Self {
            base,
            files,
            cache: Mutex::new(OpenFiles::default()),
        }
    }

    /// Creates the torrent's directories and files without keeping anything
    /// open. Existing files are left untouched: a re-added torrent finds its
    /// data instead of being truncated.
    fn prepare(&self) -> anyhow::Result<()> {
        for slot in &self.files {
            if slot.padding {
                continue;
            }
            let full = self.base.join(&slot.path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&full)
                .with_context(|| format!("cannot create {}", full.display()))?;
        }
        Ok(())
    }

    /// Closes cached handles. With `writers_only` read-only handles survive,
    /// which is what seeding needs.
    fn close(&self, writers_only: bool) {
        lock(&self.cache)
            .entries
            .retain(|_, entry| writers_only && !entry.writable);
    }

    fn handle(&self, file_id: usize, writable: bool) -> anyhow::Result<Arc<Mutex<File>>> {
        let slot = self
            .files
            .get(file_id)
            .with_context(|| format!("no file #{file_id}"))?;
        if slot.padding {
            bail!("file #{file_id} is a padding file and holds no data");
        }
        let full = self.base.join(&slot.path);

        let mut cache = lock(&self.cache);
        cache.clock += 1;
        let used = cache.clock;

        if let Some(entry) = cache.entries.get_mut(&file_id) {
            if !writable || entry.writable {
                entry.used = used;
                return Ok(Arc::clone(&entry.handle));
            }
            // A read-only handle cannot serve a write: drop it and reopen.
            cache.entries.remove(&file_id);
        }

        while cache.entries.len() >= MAX_OPEN_FILES {
            let Some(victim) = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            cache.entries.remove(&victim);
        }

        let file = open_file(&full, writable)
            .with_context(|| format!("cannot open {}", full.display()))?;
        let handle = Arc::new(Mutex::new(file));
        cache.entries.insert(
            file_id,
            OpenFile {
                handle: Arc::clone(&handle),
                writable,
                used,
            },
        );
        Ok(handle)
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        lock(&self.cache).entries.remove(&file_id);
        let full = self.base.join(filename);
        match std::fs::remove_file(&full) {
            Ok(()) => Ok(()),
            // Removing a torrent after its files were moved or deleted by hand
            // must not fail the whole removal.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        let full = self.base.join(path);
        if !full.is_dir() {
            bail!("cannot remove dir: {full:?} is not a directory");
        }
        if std::fs::read_dir(&full)?.next().is_none() {
            std::fs::remove_dir(&full).with_context(|| format!("cannot remove dir {full:?}"))?;
        }
        Ok(())
    }
}

fn open_file(path: &Path, writable: bool) -> std::io::Result<File> {
    if writable {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    } else {
        OpenOptions::new().read(true).open(path)
    }
}

/// Marks a file as sparse before it is grown to its full torrent length.
///
/// A torrent writes pieces out of order; on NTFS a normal file zero-fills every
/// gap, so a large download pays for writing the whole file in zeros before the
/// data arrives. librqbit's own storage does the same thing, and a failure here
/// only costs that zero-fill, never correctness.
#[cfg(windows)]
fn mark_sparse(file: &File) {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;

    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: the handle is alive for the call and DeviceIoControl only sets
    // the sparse attribute; no buffers are passed.
    unsafe {
        let _ = DeviceIoControl(handle, FSCTL_SET_SPARSE, None, 0, None, 0, None, None);
    }
}

#[cfg(not(windows))]
fn mark_sparse(_file: &File) {}

impl TorrentStorage for BrickmanStorage {
    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        match &mut self.backing {
            Backing::Lazy(state) => state.prepare(),
            Backing::Inner(inner) => inner.init(shared, metadata),
        }
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        match &self.backing {
            Backing::Lazy(state) => {
                let handle = state.handle(file_id, false)?;
                lock(&handle).pread_exact(offset, buf)
            }
            Backing::Inner(inner) => inner.pread_exact(file_id, offset, buf),
        }
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        match &self.backing {
            Backing::Lazy(state) => {
                let handle = state.handle(file_id, true)?;
                lock(&handle).pwrite_all(offset, buf)
            }
            Backing::Inner(inner) => inner.pwrite_all(file_id, offset, buf),
        }
    }

    fn pwrite_all_vectored(
        &self,
        file_id: usize,
        offset: u64,
        bufs: [IoSlice<'_>; 2],
    ) -> anyhow::Result<usize> {
        match &self.backing {
            Backing::Lazy(state) => {
                let handle = state.handle(file_id, true)?;
                lock(&handle).pwrite_all_vectored(offset, bufs)
            }
            Backing::Inner(inner) => inner.pwrite_all_vectored(file_id, offset, bufs),
        }
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        match &self.backing {
            Backing::Lazy(state) => state.remove_file(file_id, filename),
            Backing::Inner(inner) => inner.remove_file(file_id, filename),
        }
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        match &self.backing {
            Backing::Lazy(state) => state.remove_directory_if_empty(path),
            Backing::Inner(inner) => inner.remove_directory_if_empty(path),
        }
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        match &self.backing {
            Backing::Lazy(state) => {
                let handle = state.handle(file_id, true)?;
                let file = lock(&handle);
                mark_sparse(&file);
                file.set_len(length)?;
                Ok(())
            }
            Backing::Inner(inner) => inner.ensure_file_length(file_id, length),
        }
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        match &self.backing {
            Backing::Lazy(state) => Ok(Box::new(BrickmanStorage {
                backing: Backing::Lazy(Arc::clone(state)),
            })),
            Backing::Inner(inner) => Ok(Box::new(BrickmanStorage {
                backing: Backing::Inner(inner.take()?),
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A private folder that removes itself when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "brickman-storage-{name}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file_info(name: &str, len: u64, padding: bool) -> librqbit::file_info::FileInfo {
        librqbit::file_info::FileInfo {
            relative_filename: PathBuf::from(name),
            offset_in_torrent: 0,
            piece_range: 0..0,
            attrs: librqbit::FileDetailsAttrs {
                symlink: false,
                hidden: false,
                padding,
                executable: false,
            },
            len,
        }
    }

    fn storage(dir: &TempDir, files: &[librqbit::file_info::FileInfo]) -> BrickmanStorage {
        let state = Arc::new(StorageState::new(dir.path().to_path_buf(), files));
        state.prepare().expect("prepare");
        BrickmanStorage {
            backing: Backing::Lazy(state),
        }
    }

    fn state_of(storage: &BrickmanStorage) -> Arc<StorageState> {
        match &storage.backing {
            Backing::Lazy(state) => Arc::clone(state),
            Backing::Inner(_) => panic!("expected lazy storage"),
        }
    }

    #[test]
    fn writes_are_readable_back() {
        let dir = TempDir::new("roundtrip");
        let files = vec![
            file_info("a.bin", 64, false),
            file_info("sub/b.bin", 64, false),
        ];
        let storage = storage(&dir, &files);

        storage.pwrite_all(0, 0, b"hello").expect("write a");
        storage.pwrite_all(1, 10, b"world").expect("write b");

        let mut buf = [0u8; 5];
        storage.pread_exact(0, 0, &mut buf).expect("read a");
        assert_eq!(&buf, b"hello");
        storage.pread_exact(1, 10, &mut buf).expect("read b");
        assert_eq!(&buf, b"world");

        assert_eq!(
            std::fs::read(dir.path().join("a.bin")).expect("file a"),
            b"hello"
        );
        assert!(dir.path().join("sub/b.bin").is_file());
    }

    #[test]
    fn ensure_file_length_grows_the_file() {
        let dir = TempDir::new("length");
        let storage = storage(&dir, &[file_info("a.bin", 0, false)]);
        storage.ensure_file_length(0, 100).expect("set length");
        assert_eq!(
            std::fs::metadata(dir.path().join("a.bin"))
                .expect("metadata")
                .len(),
            100
        );
    }

    #[test]
    fn padding_files_are_not_created_and_refuse_io() {
        let dir = TempDir::new("padding");
        let storage = storage(&dir, &[file_info("pad", 0, true)]);
        assert!(!dir.path().join("pad").exists());
        assert!(storage.pread_exact(0, 0, &mut [0u8; 1]).is_err());
        assert!(storage.pwrite_all(0, 0, b"x").is_err());
    }

    #[test]
    fn cache_is_bounded_and_oldest_entries_are_evicted() {
        let dir = TempDir::new("cache");
        let files: Vec<_> = (0..MAX_OPEN_FILES + 5)
            .map(|i| file_info(&format!("f{i}.bin"), 4, false))
            .collect();
        let storage = storage(&dir, &files);
        for index in 0..files.len() {
            storage.pwrite_all(index, 0, b"x").expect("write one byte");
            storage.pread_exact(index, 0, &mut [0u8; 1]).expect("read");
        }
        assert_eq!(
            state_of(&storage).cache.lock().expect("lock").entries.len(),
            MAX_OPEN_FILES
        );
    }

    #[test]
    fn release_closes_handles_and_reads_still_work() {
        let dir = TempDir::new("release");
        let storage = storage(&dir, &[file_info("a.bin", 8, false)]);
        storage.pwrite_all(0, 0, b"12345678").expect("write");
        let state = state_of(&storage);

        state.close(false);
        assert!(state.cache.lock().expect("lock").entries.is_empty());

        let mut buf = [0u8; 8];
        storage
            .pread_exact(0, 0, &mut buf)
            .expect("read after release");
        assert_eq!(&buf, b"12345678");
    }

    #[test]
    fn take_returns_a_storage_that_still_reads() {
        let dir = TempDir::new("take");
        let storage = storage(&dir, &[file_info("a.bin", 4, false)]);
        storage.pwrite_all(0, 0, b"data").expect("write");
        let taken = storage.take().expect("take");
        let mut buf = [0u8; 4];
        taken.pread_exact(0, 0, &mut buf).expect("read");
        assert_eq!(&buf, b"data");
    }

    #[test]
    fn session_database_gives_folders_by_info_hash() {
        let dir = TempDir::new("session");
        let path = dir.path().join("session.json");
        std::fs::write(
            &path,
            r#"{"torrents":{"0":{"info_hash":"76a2a6ea125a1e5d522d32ea14886f56add452e8","trackers":[],"output_folder":"C:\\Downloads","only_files":null,"is_paused":false}}}"#,
        )
        .expect("write db");
        let registry = StorageRegistry::from_session_file(&path);
        let hash = parse_info_hash("76a2a6ea125a1e5d522d32ea14886f56add452e8").expect("hash");
        assert_eq!(
            registry.folder(&hash).as_deref(),
            Some(Path::new(r"C:\Downloads"))
        );
    }

    #[test]
    fn unknown_session_database_is_not_an_error() {
        let dir = TempDir::new("session-missing");
        let registry = StorageRegistry::from_session_file(&dir.path().join("nope.json"));
        assert!(registry.folder(&[0u8; 20]).is_none());
    }

    /// The bug this storage exists for: while a torrent writes, an archiver
    /// that opens the downloaded file and denies other writers gets a sharing
    /// violation. After the write handle is released the same open must work.
    #[cfg(windows)]
    #[test]
    fn released_write_handle_no_longer_blocks_foreign_readers() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let dir = TempDir::new("sharemode");
        let storage = storage(&dir, &[file_info("archive.zip", 16, false)]);
        storage
            .pwrite_all(0, 0, b"PK\x03\x04data data")
            .expect("write");
        let path = dir.path().join("archive.zip");
        let state = state_of(&storage);

        let reader = || {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&path)
        };

        assert!(
            reader().is_err(),
            "a live write handle must block a read-mostly open"
        );

        state.close(true);
        assert!(
            reader().is_ok(),
            "after release the archive must open while seeding"
        );
    }

    #[cfg(windows)]
    #[test]
    fn read_only_handles_do_not_block_foreign_readers() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let dir = TempDir::new("readonly");
        let storage = storage(&dir, &[file_info("archive.zip", 16, false)]);
        storage
            .pwrite_all(0, 0, b"PK\x03\x04data data")
            .expect("write");
        state_of(&storage).close(true);

        let mut buf = [0u8; 4];
        storage.pread_exact(0, 0, &mut buf).expect("read");
        assert_eq!(&buf, b"PK\x03\x04");

        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(dir.path().join("archive.zip"))
            .expect("a cached read handle must not block the archiver");
    }

    /// Downloads a torrent between two real engine sessions: the leecher
    /// writes through this storage, then releases its write handle and the
    /// finished file must open like an archiver opens it.
    #[tokio::test(flavor = "multi_thread")]
    async fn engine_download_uses_lazy_storage_and_releases_the_file() {
        use std::net::Ipv4Addr;
        use std::time::Duration;

        use anyhow::Context;
        use librqbit::{
            AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerMode, ListenerOptions,
            Session, SessionOptions,
        };

        let seed_dir = TempDir::new("e2e-seed");
        let download_dir = TempDir::new("e2e-download");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let payload = seed_dir.path().join("payload.bin");
        std::fs::write(&payload, &data).expect("write payload");

        let seeder = Session::new_with_opts(
            seed_dir.path().to_path_buf(),
            SessionOptions {
                dht: None,
                listen: Some(ListenerOptions {
                    mode: ListenerMode::TcpOnly,
                    listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                    ..Default::default()
                }),
                disable_trackers: true,
                disable_local_service_discovery: true,
                ..Default::default()
            },
        )
        .await
        .expect("seeder session");
        let (created, _seed_handle) = seeder
            .create_and_serve_torrent(&payload, CreateTorrentOptions::default())
            .await
            .expect("create and seed");
        let hash = created.info_hash().0;

        let registry = Arc::new(StorageRegistry::default());
        registry.set_folder(hash, download_dir.path().to_path_buf());
        let leecher = Session::new_with_opts(
            download_dir.path().to_path_buf(),
            SessionOptions {
                dht: None,
                listen: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                default_storage_factory: Some(
                    BrickmanStorageFactory::new(Arc::clone(&registry)).boxed(),
                ),
                ..Default::default()
            },
        )
        .await
        .expect("leecher session");

        let peer = seeder.listen_addr().expect("seeder listens");
        let handle = leecher
            .add_torrent(
                AddTorrent::TorrentFileBytes(created.as_bytes().expect("torrent bytes")),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(download_dir.path().to_string_lossy().into_owned()),
                    initial_peers: Some(vec![peer]),
                    ..Default::default()
                }),
            )
            .await
            .expect("add torrent")
            .into_handle()
            .context("handle")
            .expect("handle");

        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                match handle.stats().state {
                    librqbit::TorrentStatsState::Error => panic!("engine reported an error"),
                    librqbit::TorrentStatsState::Live if handle.stats().finished => break,
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .expect("download finished in time");

        let downloaded = std::fs::read(download_dir.path().join("payload.bin")).expect("read");
        assert_eq!(downloaded, data, "downloaded bytes must match the seed");

        // The torrent keeps seeding, but the downloaded file must not be held
        // with write access any more.
        registry.release_writers(hash);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x0000_0001;
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(download_dir.path().join("payload.bin"))
                .expect("archiver-like open after completion");
        }

        leecher.cancellation_token().cancel();
        seeder.cancellation_token().cancel();
    }
}
