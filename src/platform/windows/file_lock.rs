//! 查询占用文件的进程，并请求桌面应用正常关闭。

use std::{ffi::OsStr, os::windows::ffi::OsStrExt, path::Path, process, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS, HWND, LPARAM},
    System::RestartManager::{
        CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmMainWindow, RmOtherWindow,
        RmRegisterResources, RmStartSession,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
        WM_CLOSE,
    },
};

struct Session(u32);

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { RmEndSession(self.0) };
    }
}

pub(crate) fn holders(path: &Path) -> Vec<RM_PROCESS_INFO> {
    let Ok(path) = std::path::absolute(path) else {
        return Vec::new();
    };
    let file: Vec<u16> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();
    let mut key = [0; CCH_RM_SESSION_KEY as usize + 1];
    let mut handle = 0;
    if unsafe { RmStartSession(&raw mut handle, 0, key.as_mut_ptr()) } != ERROR_SUCCESS {
        return Vec::new();
    }
    let session = Session(handle);
    if unsafe { RmRegisterResources(session.0, 1, &file.as_ptr(), 0, ptr::null(), 0, ptr::null()) }
        != ERROR_SUCCESS
    {
        return Vec::new();
    }

    let mut entries: Vec<RM_PROCESS_INFO> = Vec::new();
    for _ in 0..3 {
        let mut needed = 0;
        let mut count = u32::try_from(entries.len()).unwrap_or_default();
        let mut reasons = 0;
        let buffer = if entries.is_empty() {
            ptr::null_mut()
        } else {
            entries.as_mut_ptr()
        };
        match unsafe {
            RmGetList(
                session.0,
                &raw mut needed,
                &raw mut count,
                buffer,
                &raw mut reasons,
            )
        } {
            ERROR_SUCCESS => {
                entries.truncate(count as usize);
                return entries;
            }
            ERROR_MORE_DATA if needed as usize > entries.len() => {
                entries.resize(needed as usize, RM_PROCESS_INFO::default())
            }
            _ => break,
        }
    }
    Vec::new()
}

pub(crate) fn can_close(entry: &RM_PROCESS_INFO) -> bool {
    entry.Process.dwProcessId != process::id()
        && [RmMainWindow, RmOtherWindow].contains(&entry.ApplicationType)
}

pub(crate) fn label(entry: &RM_PROCESS_INFO) -> String {
    let end = entry
        .strAppName
        .iter()
        .position(|&char| char == 0)
        .unwrap_or(entry.strAppName.len());
    format!(
        "{} (PID {})",
        String::from_utf16_lossy(&entry.strAppName[..end]),
        entry.Process.dwProcessId
    )
}

pub(crate) fn request_close(path: &Path, approved: &[RM_PROCESS_INFO]) {
    let pids: Vec<u32> = holders(path)
        .iter()
        .filter(|entry| {
            can_close(entry)
                && approved.iter().any(|prior| {
                    prior.Process.dwProcessId == entry.Process.dwProcessId
                        && prior.Process.ProcessStartTime.dwHighDateTime
                            == entry.Process.ProcessStartTime.dwHighDateTime
                        && prior.Process.ProcessStartTime.dwLowDateTime
                            == entry.Process.ProcessStartTime.dwLowDateTime
                })
        })
        .map(|entry| entry.Process.dwProcessId)
        .collect();
    if !pids.is_empty() {
        unsafe { EnumWindows(Some(close_window), (&raw const pids) as LPARAM) };
    }
}

unsafe extern "system" fn close_window(window: HWND, context: LPARAM) -> i32 {
    let pids = unsafe { &*(context as *const Vec<u32>) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &raw mut pid) };
    if pids.contains(&pid)
        && unsafe { IsWindowVisible(window) } != 0
        && unsafe { GetWindow(window, GW_OWNER) }.is_null()
    {
        unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
    }
    1
}
