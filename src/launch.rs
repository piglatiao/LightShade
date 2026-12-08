use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, WPARAM},
        System::DataExchange::COPYDATASTRUCT,
        UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA},
    },
    core::{Error, Result},
};
pub const TAG: usize = 0x4c534832;
pub const MAX_BYTES: usize = 64 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Command {
    Choose,
    File(PathBuf),
    Settings,
}
pub enum Launch {
    Startup,
    Command(Command),
}
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Launch> {
    let args: Vec<_> = args.into_iter().collect();
    match args.as_slice() {
        [] => Ok(Launch::Command(Command::Choose)),
        [arg] if arg == "--startup" => Ok(Launch::Startup),
        [arg] if arg == "--settings" => Ok(Launch::Command(Command::Settings)),
        [path] => Ok(Launch::Command(Command::File(std::path::absolute(
            PathBuf::from(path),
        )?))),
        _ => Err(Error::new(
            E_FAIL,
            "用法：LightShade.exe [图片或 MP4 文件路径]，或 --startup / --settings。",
        )),
    }
}
pub fn encode(command: &Command) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(command).map_err(|e| Error::new(E_FAIL, e.to_string()))?;
    if bytes.len() > MAX_BYTES {
        return Err(Error::new(E_FAIL, "启动参数过长。"));
    }
    Ok(bytes)
}
pub fn decode(bytes: &[u8]) -> Option<Command> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}
pub fn forward(owner: HWND, command: &Command) -> Result<()> {
    let bytes = encode(command)?;
    let data = COPYDATASTRUCT {
        dwData: TAG,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr() as *mut _,
    };
    let mut response = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            owner,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(std::ptr::from_ref(&data) as isize),
            SMTO_ABORTIFHUNG,
            3000,
            Some(&mut response),
        )
    };
    if sent.0 == 0 || response != 1 {
        return Err(Error::new(E_FAIL, "已运行的实例暂未响应，请稍后重试。"));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_is_silent_and_file_ipc_preserves_spaces_and_unicode() {
        assert!(matches!(
            parse([OsString::from("--startup")]).unwrap(),
            Launch::Startup
        ));
        let Launch::Command(command) = parse([OsString::from("C:\\图片目录\\a b.png")]).unwrap()
        else {
            panic!()
        };
        assert_eq!(decode(&encode(&command).unwrap()), Some(command));
        assert!(decode(b"invalid json").is_none());
        assert!(decode(&vec![0; MAX_BYTES + 1]).is_none());
        assert!(parse(["one".into(), "two".into()]).is_err());
    }
}
