use std::mem::size_of;

use windows::{
    core::{w, Error, Owned, Result, HRESULT, HSTRING},
    Win32::{
        Foundation::{ERROR_INVALID_DATA, HANDLE},
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
        UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND},
    },
};

const ELEVATED_WARNING_MESSAGE: &str =
    "检测到 Black Hole Trash 正以管理员权限运行。\n\n\
Windows 会阻止普通权限的文件资源管理器向管理员程序拖放文件，因此拖入黑洞将不会生效。\n\n\
程序即将退出。请直接双击 BlackHoleTrash.exe 或从开始菜单重新启动，不要选择“以管理员身份运行”。\n\n\
Black Hole Trash is running as administrator. Please restart it normally so File Explorer can drag files into it.";

fn token_reports_elevated(token_is_elevated: u32) -> bool {
    token_is_elevated != 0
}

pub fn is_process_elevated() -> Result<bool> {
    let mut raw_token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token)?;
    }
    let token = unsafe { Owned::new(raw_token) };

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
    let expected = size_of::<TOKEN_ELEVATION>() as u32;
    unsafe {
        GetTokenInformation(
            *token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            expected,
            &mut returned,
        )?;
    }

    if returned < expected {
        return Err(Error::new(
            HRESULT::from_win32(ERROR_INVALID_DATA.0),
            format!("GetTokenInformation returned {returned} bytes; expected at least {expected}"),
        ));
    }

    Ok(token_reports_elevated(elevation.TokenIsElevated))
}

pub fn show_elevated_warning() {
    eprintln!("{ELEVATED_WARNING_MESSAGE}");

    unsafe {
        let _ = MessageBoxW(
            None,
            &HSTRING::from(ELEVATED_WARNING_MESSAGE),
            w!("Black Hole Trash"),
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_elevation_zero_is_not_elevated() {
        assert!(!token_reports_elevated(0));
    }

    #[test]
    fn any_nonzero_token_elevation_is_elevated() {
        assert!(token_reports_elevated(1));
        assert!(token_reports_elevated(u32::MAX));
    }

    #[test]
    fn warning_explains_the_drag_drop_recovery() {
        assert!(ELEVATED_WARNING_MESSAGE.contains("管理员权限"));
        assert!(ELEVATED_WARNING_MESSAGE.contains("文件资源管理器"));
        assert!(ELEVATED_WARNING_MESSAGE.contains("拖放"));
        assert!(ELEVATED_WARNING_MESSAGE.contains("不要选择“以管理员身份运行”"));
    }

    #[test]
    fn current_process_elevation_can_be_queried() {
        assert!(is_process_elevated().is_ok());
    }
}
