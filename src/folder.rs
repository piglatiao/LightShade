use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, Metadata, ReadDir};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::{FolderSort, FolderSource, MediaEntry, MediaKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanPurpose {
    Library,
    ImageSlideshow,
}

#[derive(Clone, Copy, Debug)]
pub struct ScanLimits {
    pub max_entries: usize,
    /// The root is depth zero; zero scans only the root directory.
    pub max_depth: u8,
    /// Either this flag or the source flag explicitly enables hidden/system entries.
    pub include_hidden: bool,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_entries: 10_000,
            max_depth: 16,
            include_hidden: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct ScanResult {
    pub entries: Vec<MediaEntry>,
    /// Hidden entries, links, duplicates and unreadable entries; unsupported media is ignored.
    pub skipped: u32,
    pub truncated: bool,
    /// The first filesystem error, including its path. Successful entries remain available.
    pub error: Option<String>,
}

struct Candidate {
    entry: MediaEntry,
    modified: Option<SystemTime>,
    size: u64,
}

struct Directory {
    path: PathBuf,
    entries: ReadDir,
    depth: u8,
}

/// Scan on a worker thread: directory IO and sorting are synchronous.
/// Paths retain the supplied spelling and are never canonicalized.
pub fn scan(source: &FolderSource, purpose: ScanPurpose, limits: ScanLimits) -> ScanResult {
    let mut result = ScanResult::default();
    let root = Path::new(&source.path);
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => {
            record_error(&mut result, root, error);
            return result;
        }
    };
    if is_link(&metadata) {
        result.skipped = 1;
        result.error = Some(format!("{}: 不扫描符号链接或重解析点", root.display()));
        return result;
    }
    if !metadata.is_dir() {
        result.error = Some(format!("{}: 不是文件夹", root.display()));
        return result;
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            record_error(&mut result, root, error);
            return result;
        }
    };
    let mut directories = vec![Directory {
        path: root.to_owned(),
        entries,
        depth: 0,
    }];
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let include_hidden = source.include_hidden || limits.include_hidden;
    // A caller may request a smaller limit, but never bypass the application cap.
    let max_entries = limits.max_entries.min(10_000);
    while let Some(directory) = directories.last_mut() {
        let item = match directory.entries.next() {
            Some(item) => item,
            None => {
                directories.pop();
                continue;
            }
        };
        let depth = directory.depth;
        let item = match item {
            Ok(item) => item,
            Err(error) => {
                record_error(&mut result, &directory.path, error);
                continue;
            }
        };
        let path = item.path();
        // Filter files before metadata/error accounting: MP4 is never a failed image.
        let kind = media_kind(&path, purpose);
        let file_type = match item.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                if kind.is_some() {
                    record_error(&mut result, &path, error);
                }
                continue;
            }
        };
        if !file_type.is_dir() && kind.is_none() {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                record_error(&mut result, &path, error);
                continue;
            }
        };
        if is_link(&metadata) || (!include_hidden && is_hidden(&metadata)) {
            result.skipped = result.skipped.saturating_add(1);
            continue;
        }
        if metadata.is_dir() {
            if !source.recursive {
                continue;
            }
            if depth >= limits.max_depth {
                result.truncated = true;
                continue;
            }
            match fs::read_dir(&path) {
                Ok(entries) => directories.push(Directory {
                    path,
                    entries,
                    depth: depth + 1,
                }),
                Err(error) => record_error(&mut result, &path, error),
            }
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Some(kind) = kind else { continue };
        let Some(path) = path.to_str() else {
            result.skipped = result.skipped.saturating_add(1);
            result
                .error
                .get_or_insert_with(|| "文件路径不是有效的 Unicode".to_owned());
            continue;
        };
        if !seen.insert(path.to_lowercase()) {
            result.skipped = result.skipped.saturating_add(1);
            continue;
        }
        if candidates.len() >= max_entries {
            result.truncated = true;
            break;
        }
        candidates.push(Candidate {
            entry: MediaEntry {
                path: path.to_owned(),
                kind,
            },
            modified: metadata.modified().ok(),
            size: metadata.len(),
        });
    }
    candidates.sort_unstable_by(|a, b| {
        let order = match source.sort {
            FolderSort::Name => Ordering::Equal,
            FolderSort::Modified => b.modified.cmp(&a.modified),
            FolderSort::Size => b.size.cmp(&a.size),
        };
        order.then_with(|| natural_cmp(Path::new(&a.entry.path), Path::new(&b.entry.path)))
    });
    result.entries = candidates
        .into_iter()
        .map(|candidate| candidate.entry)
        .collect();
    result
}

fn media_kind(path: &Path, purpose: ScanPurpose) -> Option<MediaKind> {
    let extension = path.extension()?.to_str()?;
    if ["jpg", "jpeg", "png", "bmp"]
        .iter()
        .any(|item| extension.eq_ignore_ascii_case(item))
    {
        Some(MediaKind::Image)
    } else if purpose == ScanPurpose::Library && extension.eq_ignore_ascii_case("mp4") {
        Some(MediaKind::Video)
    } else {
        None
    }
}

fn record_error(result: &mut ScanResult, path: &Path, error: std::io::Error) {
    result.skipped = result.skipped.saturating_add(1);
    result
        .error
        .get_or_insert_with(|| format!("{}: {}", path.display(), error));
}

fn is_link(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return metadata.file_attributes() & 0x400 != 0; // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    false
}

fn is_hidden(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return metadata.file_attributes() & (0x2 | 0x4) != 0; // HIDDEN | SYSTEM
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

/// Compare filenames ignoring case, comparing arbitrary-length ASCII digit runs numerically.
/// Equal names use the full path for a deterministic order across directories.
pub fn natural_cmp(a: &Path, b: &Path) -> Ordering {
    let a_name = a
        .file_name()
        .unwrap_or(a.as_os_str())
        .to_string_lossy()
        .to_lowercase();
    let b_name = b
        .file_name()
        .unwrap_or(b.as_os_str())
        .to_string_lossy()
        .to_lowercase();
    compare_digits(a_name.as_bytes(), b_name.as_bytes()).then_with(|| {
        let a_path = a.to_string_lossy().to_lowercase();
        let b_path = b.to_string_lossy().to_lowercase();
        compare_digits(a_path.as_bytes(), b_path.as_bytes()).then_with(|| a_path.cmp(&b_path))
    })
}

fn compare_digits(mut a: &[u8], mut b: &[u8]) -> Ordering {
    while let (Some(&left), Some(&right)) = (a.first(), b.first()) {
        if left.is_ascii_digit() && right.is_ascii_digit() {
            let a_end = a
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(a.len());
            let b_end = b
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(b.len());
            let a_start = a[..a_end]
                .iter()
                .position(|byte| *byte != b'0')
                .unwrap_or(a_end);
            let b_start = b[..b_end]
                .iter()
                .position(|byte| *byte != b'0')
                .unwrap_or(b_end);
            let order = (a_end - a_start)
                .cmp(&(b_end - b_start))
                .then_with(|| a[a_start..a_end].cmp(&b[b_start..b_end]));
            if order != Ordering::Equal {
                return order;
            }
            a = &a[a_end..];
            b = &b[b_end..];
        } else {
            match left.cmp(&right) {
                Ordering::Equal => {
                    a = &a[1..];
                    b = &b[1..];
                }
                order => return order,
            }
        }
    }
    a.len().cmp(&b.len())
}
