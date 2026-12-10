use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
#[derive(Serialize, Deserialize)]
struct Ownership {
    version: u32,
    bytes: u64,
    fingerprint: u64,
}
#[derive(Default)]
pub struct Cleanup {
    pub removed: usize,
    pub retained: usize,
    pub failures: Vec<String>,
}
fn marker(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.owner",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}
fn fingerprint(path: &Path) -> io::Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    let mut length = 0;
    let mut buffer = [0u8; 16384];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        buffer[..read].hash(&mut hash);
        length += read as u64;
    }
    Ok((length, hash.finish()))
}
fn normal_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
}
fn generated_name(name: &str) -> bool {
    name.strip_prefix("crop-")
        .and_then(|n| n.strip_suffix(".png"))
        .is_some_and(|id| id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit()))
}
fn key(path: &Path) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|p| p.to_string_lossy().to_lowercase())
}

// Registration only follows a successful application-generated image write. Old/unowned files are never adopted.
pub fn register(path: &Path) -> io::Result<()> {
    if !normal_file(path)
        || !generated_name(&path.file_name().unwrap_or_default().to_string_lossy())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "不是应用生成的缓存文件",
        ));
    }
    let (bytes, fingerprint) = fingerprint(path)?;
    let data = serde_json::to_vec(&Ownership {
        version: 1,
        bytes,
        fingerprint,
    })?;
    let marker = marker(path);
    if fs::symlink_metadata(&marker).is_ok_and(|m| m.file_attributes() & 0x400 != 0 || !m.is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "缓存归属记录不是普通文件",
        ));
    }
    let temp = marker.with_extension(format!("owner.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| {
        file.write_all(&data)?;
        file.sync_all()
    })();
    drop(file);
    let result = result.and_then(|()| {
        use std::os::windows::ffi::OsStrExt;
        use windows::{Win32::Storage::FileSystem::*, core::PCWSTR};
        let from: Vec<u16> = temp.as_os_str().encode_wide().chain([0]).collect();
        let to: Vec<u16> = marker.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(io::Error::other)
    });
    let _ = fs::remove_file(temp);
    result
}
pub fn protected_sources(settings: &crate::config::Settings) -> Vec<PathBuf> {
    settings
        .current_media
        .iter()
        .chain(settings.recent_media.iter())
        .map(|item| PathBuf::from(&item.path))
        .chain(settings.main_image.iter().map(PathBuf::from))
        .chain(settings.slideshow.paths.iter().map(PathBuf::from))
        .chain(
            settings
                .monitor_assignments
                .iter()
                .filter_map(|item| item.media_path.as_ref())
                .map(PathBuf::from),
        )
        .collect()
}
pub fn clean(directory: &Path, protected: &[PathBuf]) -> io::Result<Cleanup> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Cleanup::default()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "缓存目录是链接或不是文件夹，未进行清理",
        ));
    }
    let protected: HashSet<_> = protected.iter().filter_map(|path| key(path)).collect();
    let mut result = Cleanup::default();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !generated_name(&name) {
            continue;
        }
        let sidecar = marker(&path);
        if !normal_file(&path)
            || !normal_file(&sidecar)
            || key(&path).is_none_or(|name| protected.contains(&name))
        {
            result.retained += 1;
            continue;
        }
        let ownership = File::open(&sidecar).and_then(|file| {
            let mut bytes = Vec::new();
            file.take(1024).read_to_end(&mut bytes)?;
            serde_json::from_slice::<Ownership>(&bytes).map_err(io::Error::other)
        });
        let valid = ownership.is_ok_and(|o| {
            o.version == 1
                && fingerprint(&path).is_ok_and(|(n, h)| n == o.bytes && h == o.fingerprint)
        });
        if !valid {
            result.retained += 1;
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                result.removed += 1;
                let _ = fs::remove_file(&sidecar);
            }
            Err(e) => result.failures.push(format!("{}：{e}", path.display())),
        }
    }
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_only_removes_owned_unmodified_unused_derivatives() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-data/cache-clean");
        fs::create_dir_all(&root).unwrap();
        let owned = root.join("crop-1111111111111111.png");
        let active = root.join("crop-2222222222222222.png");
        let source = root.join("crop-3333333333333333.png");
        let modified = root.join("crop-4444444444444444.png");
        let unknown = root.join("crop-5555555555555555.png");
        let ordinary = root.join("user-original.png");
        for path in [&owned, &active, &source, &modified, &unknown, &ordinary] {
            fs::write(path, b"original content").unwrap();
        }
        for path in [&owned, &active, &source, &modified] {
            register(path).unwrap();
        }
        fs::write(&modified, b"user replaced image").unwrap();
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("keep.png"), b"nested original").unwrap();
        let result = clean(&root, &[active.clone(), source.clone()]).unwrap();
        assert_eq!(result.removed, 1);
        assert!(!owned.exists());
        for path in [&active, &source, &unknown, &ordinary] {
            assert_eq!(fs::read(path).unwrap(), b"original content");
        }
        assert_eq!(fs::read(modified).unwrap(), b"user replaced image");
        assert!(nested.join("keep.png").exists());
        assert_eq!(clean(&root, &[active, source]).unwrap().removed, 0);
        assert!(root.starts_with(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-data")));
        fs::remove_dir_all(root).unwrap();
    }
}
