//! Where an [`AppendLog`](super::AppendLog) keeps its files: a directory, or
//! memory for tests, with injected faults and simulated power cuts.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex, MutexGuard},
};

/// The files of one log, by name. Reads and writes are positional; nothing
/// is durable before [`Media::sync`] (file contents) and [`Media::sync_dir`]
/// (names).
pub trait Media: Send + Sync {
    /// The names of the files.
    fn list(&self) -> io::Result<Vec<String>>;
    /// The length of `name`, `None` if there is no such file.
    fn len(&self, name: &str) -> io::Result<Option<u64>>;
    /// Exactly `buf.len()` bytes at `offset`; a short file is `UnexpectedEof`.
    fn read_at(&self, name: &str, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Writes `bytes` at `offset`, creating the file if it does not exist.
    fn write_at(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn set_len(&self, name: &str, len: u64) -> io::Result<()>;
    /// `fdatasync` of the file's contents.
    fn sync(&self, name: &str) -> io::Result<()>;
    fn remove(&self, name: &str) -> io::Result<()>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    /// Makes created, renamed and removed names durable.
    fn sync_dir(&self) -> io::Result<()>;
    /// Bytes of all files: apparent and, where the platform says, allocated.
    fn usage(&self) -> io::Result<(u64, Option<u64>)>;
}

/// The name of the lock file of a log directory.
pub const LOCK_FILE: &str = "lock";

/// A log directory. Holds an exclusive `flock` on its lock file for as long
/// as it lives, so two processes never append to one log.
pub struct DiskMedia {
    dir: PathBuf,
    files: Mutex<BTreeMap<String, Arc<File>>>,
    _lock: File,
    killed: AtomicBool,
}

impl DiskMedia {
    /// Opens the directory `dir`, creating it when `create`, and takes its
    /// lock. A directory another process holds is `WouldBlock`.
    pub fn open(dir: &Path, create: bool) -> io::Result<Self> {
        if create {
            std::fs::create_dir_all(dir)?;
        } else if !dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{}: no such directory", dir.display()),
            ));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE))?;
        match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("{}: locked by another process", dir.display()),
                ));
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            dir: dir.to_owned(),
            files: Mutex::default(),
            _lock: lock,
            killed: AtomicBool::new(false),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Simulates the death of the process: every later call fails, and
    /// what was written stays as a killed process leaves it. The lock is
    /// released when the handle is dropped.
    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
    }

    fn alive(&self) -> io::Result<()> {
        if self.killed.load(Ordering::SeqCst) {
            Err(io::Error::other("killed: simulated process death"))
        } else {
            Ok(())
        }
    }

    fn files(&self) -> MutexGuard<'_, BTreeMap<String, Arc<File>>> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The open handle of `name`, opened (and with `create` created) on
    /// first use.
    fn file(&self, name: &str, create: bool) -> io::Result<Arc<File>> {
        self.alive()?;
        if let Some(file) = self.files().get(name) {
            return Ok(file.clone());
        }
        let file = Arc::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(create)
                .truncate(false)
                .open(self.dir.join(name))?,
        );
        self.files().insert(name.into(), file.clone());
        Ok(file)
    }
}

impl Media for DiskMedia {
    fn list(&self) -> io::Result<Vec<String>> {
        self.alive()?;
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn len(&self, name: &str) -> io::Result<Option<u64>> {
        match self.file(name, false) {
            Ok(file) => Ok(Some(file.metadata()?.len())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_at(&self, name: &str, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file(name, false)?.read_exact_at(buf, offset)
    }

    fn write_at(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file(name, true)?.write_all_at(bytes, offset)
    }

    fn set_len(&self, name: &str, len: u64) -> io::Result<()> {
        self.file(name, true)?.set_len(len)
    }

    fn sync(&self, name: &str) -> io::Result<()> {
        self.file(name, false)?.sync_data()
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.alive()?;
        self.files().remove(name);
        match std::fs::remove_file(self.dir.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.alive()?;
        {
            let mut files = self.files();
            files.remove(from);
            files.remove(to);
        }
        std::fs::rename(self.dir.join(from), self.dir.join(to))
    }

    fn sync_dir(&self) -> io::Result<()> {
        self.alive()?;
        File::open(&self.dir)?.sync_all()
    }

    fn usage(&self) -> io::Result<(u64, Option<u64>)> {
        let (mut apparent, mut allocated) = (0, 0);
        for entry in std::fs::read_dir(&self.dir)? {
            let meta = entry?.metadata()?;
            if meta.is_file() {
                apparent += meta.len();
                allocated += meta.blocks() * 512;
            }
        }
        Ok((apparent, Some(allocated)))
    }
}

/// One file of a [`MemoryMedia`]: what readers see, and what a power cut
/// would leave.
#[derive(Clone, Default)]
struct MemoryFile {
    data: Vec<u8>,
    synced: Vec<u8>,
    /// Lowest offset changed since the last sync.
    dirty_from: Option<usize>,
}

#[derive(Default)]
struct Faults {
    writes: u32,
    syncs: u32,
    /// A failed sync loses what was written since the last one, as a
    /// kernel that dropped the dirty pages would.
    sync_loses_writes: bool,
    reads: u32,
}

#[derive(Default)]
struct MemoryState {
    files: BTreeMap<String, MemoryFile>,
    faults: Faults,
    syncs: u64,
}

/// A log in memory for tests. Directory changes are durable at once; file
/// contents are durable at [`Media::sync`], and [`Self::power_cut`] drops
/// everything written since.
#[derive(Default)]
pub struct MemoryMedia {
    state: Mutex<MemoryState>,
}

impl MemoryMedia {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn state(&self) -> MutexGuard<'_, MemoryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next `count` writes fail before writing anything.
    pub fn fail_writes(&self, count: u32) {
        self.state().faults.writes = count;
    }

    /// The next `count` syncs fail. With `lose_writes` what was written
    /// since the last sync is gone; without, it stays readable but is not
    /// durable.
    pub fn fail_syncs(&self, count: u32, lose_writes: bool) {
        let mut state = self.state();
        state.faults.syncs = count;
        state.faults.sync_loses_writes = lose_writes;
    }

    /// The next `count` reads (of contents or of a length) fail.
    pub fn fail_reads(&self, count: u32) {
        self.state().faults.reads = count;
    }

    /// Every file back to its last synced contents.
    pub fn power_cut(&self) {
        for file in self.state().files.values_mut() {
            file.data = file.synced.clone();
            file.dirty_from = None;
        }
    }

    /// Successful syncs so far.
    pub fn syncs(&self) -> u64 {
        self.state().syncs
    }

    /// A copy of the readable contents of `name`.
    pub fn contents(&self, name: &str) -> Option<Vec<u8>> {
        self.state().files.get(name).map(|file| file.data.clone())
    }

    /// Replaces `name` (readable and synced) with `bytes`: a damaged medium.
    pub fn replace(&self, name: &str, bytes: Vec<u8>) {
        self.state().files.insert(
            name.into(),
            MemoryFile {
                data: bytes.clone(),
                synced: bytes,
                dirty_from: None,
            },
        );
    }

    /// An independent copy of every file as it reads now.
    pub fn copy(&self) -> Arc<Self> {
        let files = self
            .state()
            .files
            .iter()
            .map(|(name, file)| {
                let bytes = file.data.clone();
                (
                    name.clone(),
                    MemoryFile {
                        data: bytes.clone(),
                        synced: bytes,
                        dirty_from: None,
                    },
                )
            })
            .collect();
        Arc::new(Self {
            state: Mutex::new(MemoryState {
                files,
                ..MemoryState::default()
            }),
        })
    }
}

fn injected(what: &str) -> io::Error {
    io::Error::other(format!("injected {what} failure"))
}

fn missing(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{name}: no such file"))
}

impl Media for MemoryMedia {
    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.state().files.keys().cloned().collect())
    }

    fn len(&self, name: &str) -> io::Result<Option<u64>> {
        let mut state = self.state();
        if state.faults.reads > 0 {
            state.faults.reads -= 1;
            return Err(injected("read"));
        }
        Ok(state.files.get(name).map(|file| file.data.len() as u64))
    }

    fn read_at(&self, name: &str, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut state = self.state();
        if state.faults.reads > 0 {
            state.faults.reads -= 1;
            return Err(injected("read"));
        }
        let file = state.files.get(name).ok_or_else(|| missing(name))?;
        let start = usize::try_from(offset).map_err(|_| io::ErrorKind::UnexpectedEof)?;
        let bytes = file
            .data
            .get(start..start.saturating_add(buf.len()))
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(bytes);
        Ok(())
    }

    fn write_at(&self, name: &str, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state();
        if state.faults.writes > 0 {
            state.faults.writes -= 1;
            return Err(injected("write"));
        }
        let file = state.files.entry(name.into()).or_default();
        let start = offset as usize;
        if file.data.len() < start + bytes.len() {
            file.data.resize(start + bytes.len(), 0);
        }
        file.data[start..start + bytes.len()].copy_from_slice(bytes);
        file.dirty_from = Some(file.dirty_from.map_or(start, |from| from.min(start)));
        Ok(())
    }

    fn set_len(&self, name: &str, len: u64) -> io::Result<()> {
        let mut state = self.state();
        let file = state.files.entry(name.into()).or_default();
        let len = len as usize;
        let from = file.data.len().min(len);
        file.data.resize(len, 0);
        file.dirty_from = Some(file.dirty_from.map_or(from, |old| old.min(from)));
        Ok(())
    }

    fn sync(&self, name: &str) -> io::Result<()> {
        let mut state = self.state();
        if state.faults.syncs > 0 {
            state.faults.syncs -= 1;
            let lose = state.faults.sync_loses_writes;
            if let Some(file) = state.files.get_mut(name)
                && lose
            {
                file.data = file.synced.clone();
                file.dirty_from = None;
            }
            return Err(injected("sync"));
        }
        let file = state.files.get_mut(name).ok_or_else(|| missing(name))?;
        if let Some(from) = file.dirty_from.take() {
            let from = from.min(file.synced.len());
            file.synced.truncate(from);
            file.synced.extend_from_slice(&file.data[from..]);
        }
        state.syncs += 1;
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.state().files.remove(name);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut state = self.state();
        let file = state.files.remove(from).ok_or_else(|| missing(from))?;
        state.files.insert(to.into(), file);
        Ok(())
    }

    fn sync_dir(&self) -> io::Result<()> {
        Ok(())
    }

    fn usage(&self) -> io::Result<(u64, Option<u64>)> {
        let bytes = self
            .state()
            .files
            .values()
            .map(|file| file.data.len() as u64)
            .sum();
        Ok((bytes, None))
    }
}
