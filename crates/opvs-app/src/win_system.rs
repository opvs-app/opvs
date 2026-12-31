use std::path::Path;

use crate::win_drop::{self, PopupMenuItem};

/// Пользовательское оконное сообщение для событий системного трея (`WM_APP + 1`).
pub const WM_TRAYICON: u32 = 0x8001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenRestore,
    TogglePlay,
    Quit,
}

/// Прочитанная запись автозапуска OPVS из `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsAutostartEntry {
    pub command: String,
    pub start_minimized: bool,
}

/// Формирует командную строку для записи в `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn build_autostart_command(
    exe_path: &Path,
    start_minimized: bool,
    force_portable_arg: bool,
) -> String {
    let raw = exe_path.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut cmd = format!("\"{clean}\"");
    if force_portable_arg {
        cmd.push_str(" --portable");
    }
    if start_minimized {
        cmd.push_str(" --minimized");
    }
    cmd
}

/// Разбирает строку команды автозапуска из реестра, извлекая флаг `--minimized` строго из аргументов.
pub fn parse_autostart_command(raw: &str) -> Option<WindowsAutostartEntry> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let args_tail = if let Some(after_quote) = trimmed.strip_prefix('"') {
        after_quote
            .find('"')
            .map(|end| &after_quote[end + 1..])
            .unwrap_or("")
    } else {
        trimmed
            .find(char::is_whitespace)
            .map(|pos| &trimmed[pos..])
            .unwrap_or("")
    };
    let start_minimized = args_tail
        .split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case("--minimized"));

    Some(WindowsAutostartEntry {
        command: trimmed.to_string(),
        start_minimized,
    })
}

/// Показывает нативное контекстное меню иконки OPVS в системном трее.
pub fn show_tray_context_menu(
    is_en: bool,
    has_media: bool,
    is_playing: bool,
) -> Option<TrayAction> {
    let play_label = if is_playing {
        if is_en {
            "Pause"
        } else {
            "Пауза"
        }
    } else if is_en {
        "Play"
    } else {
        "Воспроизвести"
    };

    let items = vec![
        PopupMenuItem::Action {
            id: 1,
            label: if is_en {
                "Open OPVS"
            } else {
                "Открыть OPVS"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 2,
            label: play_label.into(),
            checked: false,
            enabled: has_media,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 3,
            label: if is_en { "Quit" } else { "Выход" }.into(),
            checked: false,
            enabled: true,
        },
    ];

    match win_drop::show_popup_menu(&items)? {
        1 => Some(TrayAction::OpenRestore),
        2 => Some(TrayAction::TogglePlay),
        3 => Some(TrayAction::Quit),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    use anyhow::{bail, Result};
    use tracing::{info, warn};

    use super::{
        build_autostart_command, parse_autostart_command, WindowsAutostartEntry, WM_TRAYICON,
    };

    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;

    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTCOLOR: u32 = 0x0000_0000;
    const LR_SHARED: u32 = 0x0000_8000;

    const SM_CXICON: i32 = 11;
    const SM_CYICON: i32 = 12;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;

    const SW_HIDE: i32 = 0;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;

    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;

    const TRAY_ICON_UID: u32 = 0x4F50_5653; // "OPVS"

    // В Win32 x64 HKEY_CURRENT_USER sign-extended: (HKEY)(ULONG_PTR)((LONG)0x80000001)
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE_NAME: &str = "OPVS";

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    #[repr(C)]
    pub(super) struct NotifyIconDataW {
        cb_size: u32,
        hwnd: isize,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: isize,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: Guid,
        h_balloon_icon: isize,
    }

    impl Default for NotifyIconDataW {
        fn default() -> Self {
            Self {
                cb_size: std::mem::size_of::<Self>() as u32,
                hwnd: 0,
                u_id: TRAY_ICON_UID,
                u_flags: 0,
                u_callback_message: 0,
                h_icon: 0,
                sz_tip: [0; 128],
                dw_state: 0,
                dw_state_mask: 0,
                sz_info: [0; 256],
                u_timeout_or_version: 0,
                sz_info_title: [0; 64],
                dw_info_flags: 0,
                guid_item: Guid::default(),
                h_balloon_icon: 0,
            }
        }
    }

    static TRAY_INSTALLED: AtomicBool = AtomicBool::new(false);
    static TASKBAR_CREATED_MSG: OnceLock<u32> = OnceLock::new();

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }

    #[link(name = "user32")]
    extern "system" {
        fn LoadImageW(
            hinst: isize,
            name: *const u16,
            r#type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> isize;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn SendMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn BringWindowToTop(hwnd: isize) -> i32;
        fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: isize, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn fill_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (slot, unit) in dst.iter_mut().take(127).zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    unsafe fn load_embedded_icon(cx: i32, cy: i32) -> isize {
        let hinst = GetModuleHandleW(std::ptr::null());
        if hinst == 0 {
            return 0;
        }
        // Ресурс #1 вшит через crates/opvs-app/build.rs (`set_icon_with_id(..., "1")`)
        #[allow(clippy::manual_dangling_ptr)]
        let res_id = 1usize as *const u16;
        LoadImageW(
            hinst,
            res_id,
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR | LR_SHARED,
        )
    }

    pub fn taskbar_created_msg() -> u32 {
        *TASKBAR_CREATED_MSG.get_or_init(|| unsafe {
            let name = to_wide_nul("TaskbarCreated");
            RegisterWindowMessageW(name.as_ptr())
        })
    }

    /// Устанавливает фирменную иконку OPVS (`ICON_BIG` + `ICON_SMALL`) на Win32 HWND
    /// (исправляет дефолтную иконку окна в превью панели задач и Alt+Tab).
    pub fn apply_app_icon_to_hwnd(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            let big = load_embedded_icon(
                GetSystemMetrics(SM_CXICON).max(32),
                GetSystemMetrics(SM_CYICON).max(32),
            );
            let small = load_embedded_icon(
                GetSystemMetrics(SM_CXSMICON).max(16),
                GetSystemMetrics(SM_CYSMICON).max(16),
            );
            if big != 0 {
                let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG, big);
            }
            if small != 0 {
                let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small);
            }
        }
    }

    pub fn install_tray_icon(hwnd: isize, tooltip: &str) -> bool {
        if hwnd == 0 {
            return false;
        }
        unsafe {
            let hicon = load_embedded_icon(
                GetSystemMetrics(SM_CXSMICON).max(16),
                GetSystemMetrics(SM_CYSMICON).max(16),
            );
            let mut nid = NotifyIconDataW {
                hwnd,
                u_flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                u_callback_message: WM_TRAYICON,
                h_icon: hicon,
                ..Default::default()
            };
            fill_tip(&mut nid.sz_tip, tooltip);

            let ok = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
            if ok {
                TRAY_INSTALLED.store(true, Ordering::Release);
                info!("Windows system tray icon installed");
            } else {
                warn!("Shell_NotifyIconW(NIM_ADD) failed");
            }
            ok
        }
    }

    pub fn reinstall_tray_icon_if_active(hwnd: isize, tooltip: &str) {
        if TRAY_INSTALLED.load(Ordering::Acquire) {
            let _ = install_tray_icon(hwnd, tooltip);
        }
    }

    pub fn update_tray_tooltip(hwnd: isize, tooltip: &str) {
        if hwnd == 0 || !TRAY_INSTALLED.load(Ordering::Acquire) {
            return;
        }
        unsafe {
            let mut nid = NotifyIconDataW {
                hwnd,
                u_flags: NIF_TIP,
                ..Default::default()
            };
            fill_tip(&mut nid.sz_tip, tooltip);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn remove_tray_icon(hwnd: isize) {
        if hwnd == 0 || !TRAY_INSTALLED.swap(false, Ordering::AcqRel) {
            return;
        }
        unsafe {
            let nid = NotifyIconDataW {
                hwnd,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    pub fn hide_window_to_tray(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    pub fn restore_window_from_tray(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    /// Читает текущую запись автозапуска OPVS из `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
    pub fn read_windows_autostart() -> Option<WindowsAutostartEntry> {
        let subkey = to_wide_nul(RUN_SUBKEY);
        let value_name = to_wide_nul(RUN_VALUE_NAME);

        unsafe {
            let mut hkey: isize = 0;
            let rc = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            );
            if rc != ERROR_SUCCESS {
                return None;
            }

            let mut reg_type: u32 = 0;
            let mut cb_data: u32 = 0;
            let q1 = RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut reg_type,
                std::ptr::null_mut(),
                &mut cb_data,
            );
            if q1 != ERROR_SUCCESS
                || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ)
                || cb_data == 0
                || cb_data > 32_768
            {
                let _ = RegCloseKey(hkey);
                return None;
            }

            let mut wide = vec![0u16; (cb_data as usize).div_ceil(2)];
            let mut read_bytes = (wide.len() * std::mem::size_of::<u16>()) as u32;
            let q2 = RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut reg_type,
                wide.as_mut_ptr().cast::<u8>(),
                &mut read_bytes,
            );
            let _ = RegCloseKey(hkey);
            if q2 != ERROR_SUCCESS {
                return None;
            }

            let u16_count = (read_bytes as usize / 2).min(wide.len());
            let slice = &wide[..u16_count];
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let raw = String::from_utf16_lossy(&slice[..nul_pos]);
            parse_autostart_command(&raw)
        }
    }

    pub fn sync_windows_autostart(
        enabled: bool,
        start_minimized: bool,
        force_portable_arg: bool,
    ) -> Result<()> {
        let subkey = to_wide_nul(RUN_SUBKEY);
        let value_name = to_wide_nul(RUN_VALUE_NAME);

        unsafe {
            let mut hkey: isize = 0;
            if enabled {
                let exe = std::env::current_exe()?;
                let cmd = build_autostart_command(&exe, start_minimized, force_portable_arg);
                let wide_cmd = to_wide_nul(&cmd);

                let rc = RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    KEY_SET_VALUE,
                    std::ptr::null(),
                    &mut hkey,
                    std::ptr::null_mut(),
                );
                if rc != ERROR_SUCCESS {
                    bail!("RegCreateKeyExW failed with code {rc}");
                }
                let set_rc = RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide_cmd.as_ptr().cast::<u8>(),
                    (wide_cmd.len() * std::mem::size_of::<u16>()) as u32,
                );
                let _ = RegCloseKey(hkey);
                if set_rc != ERROR_SUCCESS {
                    bail!("RegSetValueExW failed with code {set_rc}");
                }
                info!(command = %cmd, "Windows autostart enabled");
            } else {
                let rc = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut hkey,
                );
                if rc == ERROR_FILE_NOT_FOUND {
                    return Ok(());
                }
                if rc != ERROR_SUCCESS {
                    bail!("RegOpenKeyExW failed with code {rc}");
                }
                let del_rc = RegDeleteValueW(hkey, value_name.as_ptr());
                let _ = RegCloseKey(hkey);
                if del_rc != ERROR_SUCCESS && del_rc != ERROR_FILE_NOT_FOUND {
                    bail!("RegDeleteValueW failed with code {del_rc}");
                }
                info!("Windows autostart disabled");
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub use imp::{
    apply_app_icon_to_hwnd, hide_window_to_tray, install_tray_icon, read_windows_autostart,
    reinstall_tray_icon_if_active, remove_tray_icon, restore_window_from_tray,
    sync_windows_autostart, taskbar_created_msg, update_tray_tooltip,
};

#[cfg(not(target_os = "windows"))]
pub fn taskbar_created_msg() -> u32 {
    0
}

#[cfg(not(target_os = "windows"))]
pub fn apply_app_icon_to_hwnd(_hwnd: isize) {}

#[cfg(not(target_os = "windows"))]
pub fn install_tray_icon(_hwnd: isize, _tooltip: &str) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn reinstall_tray_icon_if_active(_hwnd: isize, _tooltip: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn update_tray_tooltip(_hwnd: isize, _tooltip: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn remove_tray_icon(_hwnd: isize) {}

#[cfg(not(target_os = "windows"))]
pub fn hide_window_to_tray(_hwnd: isize) {}

#[cfg(not(target_os = "windows"))]
pub fn restore_window_from_tray(_hwnd: isize) {}

#[cfg(not(target_os = "windows"))]
pub fn read_windows_autostart() -> Option<WindowsAutostartEntry> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn sync_windows_autostart(
    _enabled: bool,
    _start_minimized: bool,
    _force_portable_arg: bool,
) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn autostart_command_quotes_exe_strips_verbatim_and_adds_flags() {
        assert_eq!(
            build_autostart_command(
                Path::new(r"\\?\C:\Program Files\OPVS\opvs.exe"),
                false,
                false
            ),
            r#""C:\Program Files\OPVS\opvs.exe""#
        );
        assert_eq!(
            build_autostart_command(Path::new(r"D:\Tools\OPVS\opvs.exe"), true, false),
            r#""D:\Tools\OPVS\opvs.exe" --minimized"#
        );
        assert_eq!(
            build_autostart_command(Path::new(r"D:\Tools\OPVS\opvs.exe"), true, true),
            r#""D:\Tools\OPVS\opvs.exe" --portable --minimized"#
        );
    }

    #[test]
    fn parse_autostart_command_detects_minimized_only_in_args() {
        assert_eq!(parse_autostart_command("   "), None);

        let min = parse_autostart_command(r#""C:\OPVS\opvs.exe" --portable --MINIMIZED"#).unwrap();
        assert!(min.start_minimized);

        let normal = parse_autostart_command(r#""C:\--minimized\opvs.exe""#).unwrap();
        assert!(!normal.start_minimized);
    }

    #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
    #[test]
    fn notify_icon_data_matches_win64_abi_size() {
        assert_eq!(std::mem::size_of::<imp::NotifyIconDataW>(), 976);
    }
}
