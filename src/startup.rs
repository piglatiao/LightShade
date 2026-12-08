use std::{
    fs,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::E_FAIL,
        Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
        System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ,
        },
        UI::Shell::{
            FOLDERID_Startup, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, SLGP_RAWPATH,
            ShellLink,
        },
    },
    core::{Error, Interface, PCWSTR, Result, w},
};
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Disabled,
    Enabled,
    NeedsRepair,
}
impl Status {
    pub fn text(&self) -> &'static str {
        match self {
            Self::Disabled => "开机启动：未启用",
            Self::Enabled => "开机启动：已启用",
            Self::NeedsRepair => "启动快捷方式失效或位置已变更，请勾选后应用以修复。",
        }
    }
}
fn shortcut() -> Result<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None)?;
        let directory = PathBuf::from(std::ffi::OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(directory.join("LightShade.lnk"))
    }
}
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}
fn io(error: std::io::Error) -> Error {
    Error::new(E_FAIL, error.to_string())
}
pub fn status() -> Result<Status> {
    status_at(&shortcut()?, &std::env::current_exe().map_err(io)?)
}
pub fn set_enabled(enabled: bool) -> Result<()> {
    set_at(&shortcut()?, &std::env::current_exe().map_err(io)?, enabled)
}
fn status_at(path: &Path, exe: &Path) -> Result<Status> {
    if !path.exists() {
        return Ok(Status::Disabled);
    }
    let inspect = (|| unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let persist: IPersistFile = link.cast()?;
        let path = wide(path);
        persist.Load(PCWSTR(path.as_ptr()), STGM_READ)?;
        let mut target = vec![0u16; 32768];
        link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
        let end = target.iter().position(|&c| c == 0).unwrap_or(target.len());
        let target = PathBuf::from(std::ffi::OsString::from_wide(&target[..end]));
        let mut args = [0u16; 64];
        link.GetArguments(&mut args)?;
        let end = args.iter().position(|&c| c == 0).unwrap_or(args.len());
        let matches = fs::canonicalize(&target)
            .ok()
            .zip(fs::canonicalize(exe).ok())
            .is_some_and(|(target, exe)| target.as_os_str().eq_ignore_ascii_case(exe.as_os_str()));
        Ok::<_, Error>(
            target.is_file() && matches && String::from_utf16_lossy(&args[..end]) == "--startup",
        )
    })();
    Ok(if inspect.unwrap_or(false) {
        Status::Enabled
    } else {
        Status::NeedsRepair
    })
}
fn set_at(path: &Path, exe: &Path, enabled: bool) -> Result<()> {
    if !enabled {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io(e)),
        }
    }
    if !exe.is_file() {
        return Err(Error::new(E_FAIL, "程序文件不存在，无法创建启动快捷方式。"));
    }
    fs::create_dir_all(path.parent().ok_or(E_FAIL)?).map_err(io)?;
    let temp_path = path.with_extension(format!(
        "{}.{}.tmp.lnk",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let temp = Temp(temp_path);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let executable = wide(exe);
        let directory = wide(exe.parent().ok_or(E_FAIL)?);
        link.SetPath(PCWSTR(executable.as_ptr()))?;
        link.SetArguments(w!("--startup"))?;
        link.SetWorkingDirectory(PCWSTR(directory.as_ptr()))?;
        link.SetDescription(w!("LightShade 桌面壁纸"))?;
        let persist: IPersistFile = link.cast()?;
        let temporary = wide(&temp.0);
        persist.Save(PCWSTR(temporary.as_ptr()), true)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .open(&temp.0)
        .and_then(|f| f.sync_all())
        .map_err(io)?;
    if status_at(&temp.0, exe)? != Status::Enabled {
        return Err(Error::new(E_FAIL, "启动快捷方式校验失败。"));
    }
    let from = wide(&temp.0);
    let to = wide(path);
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    #[test]
    fn shortcut_enable_disable_and_moved_exe_are_verified_in_workspace_only() {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe {
                    CoUninitialize();
                }
            }
        }
        let _com = Apartment;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-data/startup");
        fs::create_dir_all(&root).unwrap();
        let exe = root.join("程序 文件.exe");
        fs::write(&exe, b"fixture, never executed").unwrap();
        let link = root.join("LightShade.lnk");
        set_at(&link, &exe, false).unwrap();
        assert_eq!(status_at(&link, &exe).unwrap(), Status::Disabled);
        set_at(&link, &exe, true).unwrap();
        assert_eq!(status_at(&link, &exe).unwrap(), Status::Enabled);
        let moved = root.join("moved.exe");
        fs::rename(&exe, &moved).unwrap();
        assert_eq!(status_at(&link, &moved).unwrap(), Status::NeedsRepair);
        set_at(&link, &moved, true).unwrap();
        assert_eq!(status_at(&link, &moved).unwrap(), Status::Enabled);
        set_at(&link, &moved, false).unwrap();
        assert!(!link.exists());
        assert!(moved.is_file());
        fs::remove_file(moved).unwrap();
    }
}
