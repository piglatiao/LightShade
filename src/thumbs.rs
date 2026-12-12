//! Disposable preview cache. All disk work is performed by the thumbnail worker.
use crate::picture::Picture;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{Foundation::COLORREF, Storage::FileSystem::*},
    core::PCWSTR,
};

pub const DISK_LIMIT: u64 = 256 * 1024 * 1024;
const FILE_LIMIT: u64 = 8 * 1024 * 1024;
const MEMORY_LIMIT: usize = 8 * 1024 * 1024;
pub const FAILURE_TTL: Duration = Duration::from_secs(10);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Missing,
    AccessDenied,
    Unsupported,
    Decode,
    Changed,
}
impl FailureKind {
    pub fn from_io(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            io::ErrorKind::PermissionDenied => Self::AccessDenied,
            _ => Self::Decode,
        }
    }
    pub fn from_decode(error: &windows::core::Error) -> Self {
        match error.code().0 as u32 {
            0x80070002 | 0x80070003 => Self::Missing,
            0x80070005 => Self::AccessDenied,
            0x88982f07 | 0x88982f50 => Self::Unsupported,
            _ => Self::Decode,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    pub path: String,
    pub bytes: u64,
    pub modified_ns: u128,
    pub size: (u32, u32),
    pub purpose: u8,
    pub background: u32,
}
impl Identity {
    pub fn new(
        path: &Path,
        size: (u32, u32),
        purpose: u8,
        background: COLORREF,
    ) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "素材不是文件"));
        }
        Ok(Self {
            path: normalized(path),
            bytes: metadata.len(),
            modified_ns: metadata
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            size,
            purpose,
            background: background.0,
        })
    }
    pub fn key(&self) -> u64 {
        let mut value = fnv(self.path.as_bytes());
        for bytes in [
            self.modified_ns.to_le_bytes().to_vec(),
            self.bytes.to_le_bytes().to_vec(),
            self.size.0.to_le_bytes().to_vec(),
            self.size.1.to_le_bytes().to_vec(),
            vec![self.purpose],
            self.background.to_le_bytes().to_vec(),
        ] {
            value = extend(value, &bytes);
        }
        value
    }
    fn unchanged(&self) -> bool {
        Self::new(
            Path::new(&self.path),
            self.size,
            self.purpose,
            COLORREF(self.background),
        )
        .is_ok_and(|id| id == *self)
    }
}
fn normalized(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_owned())
        .to_string_lossy()
        .to_lowercase()
}
fn extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    hash
}
fn fnv(bytes: &[u8]) -> u64 {
    extend(0xcbf29ce484222325, bytes)
}

#[derive(Serialize, Deserialize)]
struct Metadata {
    version: u32,
    identity: Identity,
    source_size: (u32, u32),
    preview_size: (u32, u32),
    #[serde(default)]
    duration_100ns: Option<u64>,
    generated: u64,
    bytes: u64,
    fingerprint: u64,
}
#[derive(Default)]
pub struct Cleanup {
    pub removed: usize,
    pub retained: usize,
    pub freed_bytes: u64,
    pub failures: Vec<String>,
}

pub struct Cache {
    directory: Option<PathBuf>,
    memory: VecDeque<(Identity, Picture)>,
    failures: HashMap<PathBuf, (Instant, FailureKind)>,
}
impl Cache {
    pub fn new(directory: Option<PathBuf>) -> Self {
        let directory =
            directory.filter(|path| fs::create_dir_all(path).is_ok() && normal_dir(path));
        if let Some(path) = &directory {
            let _ = clean(path, DISK_LIMIT);
        }
        Self {
            directory,
            memory: VecDeque::new(),
            failures: HashMap::new(),
        }
    }
    pub fn failure(&mut self, path: &Path) -> Option<FailureKind> {
        self.failures
            .retain(|_, (time, _)| time.elapsed() < FAILURE_TTL);
        self.failures.get(path).map(|(_, failure)| *failure)
    }
    pub fn failed(&mut self, path: PathBuf, kind: FailureKind) {
        self.failures
            .retain(|_, (time, _)| time.elapsed() < FAILURE_TTL);
        if self.failures.len() >= 10000 {
            self.failures.clear();
        }
        self.failures.insert(path, (Instant::now(), kind));
    }
    pub fn get(&mut self, identity: &Identity) -> Option<Picture> {
        if let Some(index) = self.memory.iter().position(|(id, _)| id == identity) {
            let entry = self.memory.remove(index)?;
            let picture = entry.1.clone();
            self.memory.push_back(entry);
            return Some(picture);
        }
        let directory = self.directory.as_ref()?;
        if !normal_dir(directory) {
            return None;
        }
        let path = directory.join(format!("t-{:016x}.jpg", identity.key()));
        let metadata = owned(&path)?;
        if metadata.identity != *identity {
            return None;
        }
        let picture = (|| {
            let mut picture = Picture::load_preview(
                &path,
                metadata.preview_size,
                COLORREF(identity.background),
                false,
            )
            .ok()?;
            if picture.source_size() != metadata.preview_size {
                return None;
            }
            picture.restore_source_size(metadata.source_size).ok()?;
            picture.set_duration_100ns(metadata.duration_100ns);
            Some(picture)
        })();
        if picture.is_none() {
            // Delete only a pair whose bytes still match our ownership record.
            if owned(&path).is_some() {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(path.with_extension("json"));
            }
        } else if let Ok(file) = OpenOptions::new()
            .write(true)
            .open(path.with_extension("json"))
        {
            let _ = file.set_times(fs::FileTimes::new().set_modified(SystemTime::now()));
        }
        if let Some(picture) = &picture {
            self.remember(identity.clone(), picture.clone());
        }
        picture
    }
    fn remember(&mut self, identity: Identity, picture: Picture) {
        // High definition pictures are owned by the selected/crop view, not retained here.
        if identity.purpose != 0 {
            return;
        }
        self.memory.retain(|(id, _)| {
            id != &identity && (identity.purpose == 0 || id.purpose != identity.purpose)
        });
        self.memory.push_back((identity, picture));
        while self
            .memory
            .iter()
            .map(|(_, p)| p.pixel_bytes())
            .sum::<usize>()
            > MEMORY_LIMIT
            || self.memory.iter().filter(|(id, _)| id.purpose == 0).count() > 6
        {
            self.memory.pop_front();
        }
    }
    /// A failed write is deliberately invisible to the caller: decoded memory remains usable.
    pub fn put(&mut self, identity: Identity, picture: &Picture) {
        self.remember(identity.clone(), picture.clone());
        if let Some(directory) = &self.directory {
            let _ = store(directory, identity, picture);
        }
    }
}
fn normal_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.file_attributes() & 0x400 == 0)
}
fn normal_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && meta.file_attributes() & 0x400 == 0)
}
fn fingerprint(path: &Path) -> io::Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let (mut length, mut hash) = (0, 0xcbf29ce484222325);
    let mut buffer = [0u8; 16384];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        length += read as u64;
        if length > FILE_LIMIT {
            return Err(io::Error::other("缓存超过单文件上限"));
        }
        hash = extend(hash, &buffer[..read]);
    }
    Ok((length, hash))
}
fn generated(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("t-"))
        .and_then(|name| name.strip_suffix(".jpg"))
        .is_some_and(|name| {
            name.len() == 16
                && name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}
fn ownership_record(path: &Path) -> Option<Metadata> {
    let sidecar = path.with_extension("json");
    if !generated(path) || !normal_file(path) || !normal_file(&sidecar) {
        return None;
    }
    let metadata: Metadata = serde_json::from_reader(File::open(sidecar).ok()?.take(65536)).ok()?;
    if metadata.version != 1
        || path.file_stem()?.to_str()? != format!("t-{:016x}", metadata.identity.key())
        || metadata.preview_size.0 == 0
        || metadata.preview_size.1 == 0
        || metadata.preview_size.0 > metadata.identity.size.0
        || metadata.preview_size.1 > metadata.identity.size.1
    {
        return None;
    }
    Some(metadata)
}
fn owned(path: &Path) -> Option<Metadata> {
    let metadata = ownership_record(path)?;
    let mut header = [0u8; 3];
    File::open(path).ok()?.read_exact(&mut header).ok()?;
    if header != [0xff, 0xd8, 0xff]
        || !fingerprint(path)
            .is_ok_and(|(bytes, hash)| bytes == metadata.bytes && hash == metadata.fingerprint)
    {
        return None;
    }
    Some(metadata)
}
struct Temporary(PathBuf);
impl Temporary {
    fn new(directory: &Path) -> io::Result<Self> {
        let path = directory.join(format!(
            "thumb-{}-{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    let from: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(io::Error::other)
}
fn store(directory: &Path, identity: Identity, picture: &Picture) -> io::Result<()> {
    if !normal_dir(directory) || !identity.unchanged() {
        return Err(io::Error::other("缓存源已更改"));
    }
    let path = directory.join(format!("t-{:016x}.jpg", identity.key()));
    let sidecar = path.with_extension("json");
    // Never adopt or overwrite a file without a matching application ownership record.
    if path.try_exists()? || sidecar.try_exists()? {
        if ownership_record(&path).is_none_or(|meta| meta.identity != identity) {
            return Err(io::Error::other("保留未归属或已修改的缓存"));
        }
    }
    let temp = Temporary::new(directory)?;
    picture.write_jpeg(&temp.0).map_err(io::Error::other)?;
    let (bytes, fingerprint) = fingerprint(&temp.0)?;
    let metadata = Metadata {
        version: 1,
        identity: identity.clone(),
        source_size: picture.source_size(),
        preview_size: picture.preview_size(),
        duration_100ns: picture.duration_100ns(),
        generated: now(),
        bytes,
        fingerprint,
    };
    let marker = Temporary::new(directory)?;
    let mut file = OpenOptions::new().write(true).open(&marker.0)?;
    file.write_all(&serde_json::to_vec(&metadata)?)?;
    file.sync_all()?;
    drop(file);
    OpenOptions::new().write(true).open(&temp.0)?.sync_all()?;
    if !identity.unchanged() {
        return Err(io::Error::other("缓存源已更改"));
    }
    if (path.try_exists()? || sidecar.try_exists()?)
        && ownership_record(&path).is_none_or(|meta| meta.identity != identity)
    {
        return Err(io::Error::other("写入期间缓存归属已变化"));
    }
    replace(&temp.0, &path)?;
    replace(&marker.0, &sidecar)?;
    let _ = clean(directory, DISK_LIMIT);
    Ok(())
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// No recursion; unowned, modified, and reparse files are always retained.
pub fn clean(directory: &Path, limit: u64) -> io::Result<Cleanup> {
    let mut report = Cleanup::default();
    if !directory.try_exists()? {
        return Ok(report);
    }
    if !normal_dir(directory) {
        return Err(io::Error::other("缓存目录不是普通目录"));
    }
    let mut entries = Vec::new();
    let mut total = 0u64;
    for entry in fs::read_dir(directory)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.failures.push(error.to_string());
                continue;
            }
        };
        let path = entry.path();
        if !generated(&path) {
            continue;
        }
        let Some(meta) = owned(&path) else {
            report.retained += 1;
            continue;
        };
        let sidecar = path.with_extension("json");
        let stamp = fs::metadata(&sidecar)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        let bytes = meta.bytes + fs::metadata(&sidecar).map_or(0, |m| m.len());
        total = total.saturating_add(bytes);
        let stale = !meta.identity.unchanged() || now().saturating_sub(meta.generated) > 30 * 86400;
        entries.push((!stale, stamp, path, bytes));
    }
    entries.sort_by_key(|(fresh, stamp, _, _)| (*fresh, *stamp));
    for (fresh, _, path, bytes) in entries {
        if fresh && total <= limit {
            report.retained += 1;
            continue;
        }
        if owned(&path).is_none() {
            report.retained += 1;
            continue;
        }
        let sidecar = path.with_extension("json");
        let marker_bytes = fs::metadata(&sidecar).map_or(0, |m| m.len());
        match fs::remove_file(&path) {
            Ok(()) => {
                report.removed += 1;
                total = total.saturating_sub(bytes);
                report.freed_bytes += bytes - marker_bytes;
                match fs::remove_file(&sidecar) {
                    Ok(()) => report.freed_bytes += marker_bytes,
                    Err(error) => report
                        .failures
                        .push(format!("{}：{error}", sidecar.display())),
                }
            }
            Err(error) => report.failures.push(format!("{}：{error}", path.display())),
        }
    }
    Ok(report)
}
