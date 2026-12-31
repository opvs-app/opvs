use std::path::{Path, PathBuf};
use std::sync::Arc;

use opvs_core::{HotkeyAction, KeyCombo, Keymap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEditAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl TextEditAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cut => "cut",
            Self::Copy => "copy",
            Self::Paste => "paste",
            Self::SelectAll => "select_all",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClick {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SmtcPlaybackStatus {
    #[default]
    Closed,
    Stopped,
    Paused,
    Playing,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SmtcSnapshot {
    pub status: SmtcPlaybackStatus,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub is_audio: bool,
    pub can_next: bool,
    pub can_prev: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyCaptureResult {
    Captured(KeyCombo),
    Cancelled,
}

pub struct WindowHookHandlers {
    pub on_drop: Box<dyn Fn(Vec<PathBuf>) + Send + 'static>,
    pub on_hotkey: Box<dyn Fn(HotkeyAction) + Send + 'static>,
    pub on_hotkey_captured: Box<dyn Fn(HotkeyCaptureResult) + Send + 'static>,
    pub on_media_command: Arc<dyn Fn(MediaCommand) + Send + Sync + 'static>,
    pub on_text_edit: Box<dyn Fn(TextEditAction) + Send + 'static>,
    pub on_tray_click: Box<dyn Fn(TrayClick) + Send + 'static>,
    pub on_close_to_tray: Box<dyn Fn() + Send + 'static>,
    pub on_minimized: Box<dyn Fn() + Send + 'static>,
    pub on_main_deactivated: Box<dyn Fn(bool) + Send + 'static>,
    pub on_popup_close_requested: Box<dyn Fn(String) + Send + 'static>,
}

#[derive(Debug, Clone)]
pub enum PopupMenuItem {
    Action {
        id: u32,
        label: String,
        checked: bool,
        enabled: bool,
    },
    Separator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WinRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WinRect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupHAlign {
    Left { margin_px: i32 },
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedPopupLayout {
    pub h_align: PopupHAlign,
    pub top_margin_px: i32,
    pub bottom_margin_px: i32,
    pub max_w_inset_px: i32,
    pub min_w_px: i32,
    pub min_h_px: i32,
    pub target_w_px: i32,
    pub target_h_px: i32,
}

/// Вычисляет целевой прямоугольник owned popup-окна в реальном времени при сдвиге/ресайзе главного окна.
pub fn compute_followed_popup_rect(
    layout: OwnedPopupLayout,
    main: WinRect,
    cur_w: i32,
    cur_h: i32,
) -> WinRect {
    let min_w = layout.min_w_px.max(1);
    let max_w = (main.width() - layout.max_w_inset_px).max(min_w);
    let desired_w = if layout.target_w_px > 0 {
        layout.target_w_px
    } else {
        cur_w.max(min_w)
    };
    let w = desired_w.clamp(min_w, max_w);

    let min_h = layout.min_h_px.max(1);
    let avail_h = (main.height() - layout.top_margin_px - layout.bottom_margin_px).max(min_h);
    let desired_h = if layout.target_h_px > 0 {
        layout.target_h_px
    } else {
        cur_h.max(min_h)
    };
    let h = desired_h.clamp(min_h, avail_h);

    let x = match layout.h_align {
        PopupHAlign::Left { margin_px } => main.left + margin_px,
        PopupHAlign::Center => main.left + (main.width() - w) / 2,
    };
    let y = main.top + layout.top_margin_px;

    WinRect {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEdgeX {
    OuterRight,
    OuterLeft,
    InnerLeft,
    InnerRight,
    Offset(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEdgeY {
    InnerTop,
    InnerBottom,
    OuterBottom,
    OuterTop,
    Offset(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockAnchor {
    pub x: DockEdgeX,
    pub y: DockEdgeY,
}

/// Нормализует путь для `explorer.exe`: снимает `\\?\` и заменяет `/` на `\`.
pub fn normalize_explorer_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    trimmed.replace('/', "\\")
}

/// Зажимает прямоугольник окна `(x, y, cw, ch)` строго внутрь рабочей области монитора `work`,
/// чтобы откреплённое окно никогда не уезжало за край экрана.
pub fn clamp_rect_to_work_area(x: i32, y: i32, cw: i32, ch: i32, work: WinRect) -> (i32, i32) {
    let nx = if cw >= work.width() {
        work.left
    } else {
        x.clamp(work.left, work.right - cw)
    };
    let ny = if ch >= work.height() {
        work.top
    } else {
        y.clamp(work.top, work.bottom - ch)
    };
    (nx, ny)
}

/// Подбирает видимую позицию для открепляемого окна рядом с главным окном:
/// сначала снаружи справа -> если не влезает в `work`, снаружи слева ->
/// если и там тесно, внутри главного окна у правого края, с жёстким клампом в `work`.
pub fn place_floating_in_work_area(
    main: WinRect,
    cw: i32,
    ch: i32,
    top_offset: i32,
    inner_margin: i32,
    work: Option<WinRect>,
) -> (i32, i32) {
    let cand_y = main.top + top_offset;
    let Some(w) = work else {
        return (main.right, cand_y);
    };

    let right_x = main.right;
    let left_x = main.left - cw;
    let cand_x = if right_x + cw <= w.right && right_x >= w.left {
        right_x
    } else if left_x >= w.left && left_x + cw <= w.right {
        left_x
    } else {
        main.right - cw - inner_margin
    };

    clamp_rect_to_work_area(cand_x, cand_y, cw, ch, w)
}

/// Магнитное прилипание плавающего окна к краям главного окна OPVS и рабочей области монитора.
pub fn snap_floating_rect_px(
    cand: WinRect,
    main: Option<WinRect>,
    work: Option<WinRect>,
    thresh: i32,
) -> WinRect {
    let cw = cand.width();
    let ch = cand.height();
    let mut x = cand.left;
    let mut y = cand.top;
    let mut snapped_x = false;
    let mut snapped_y = false;

    if let Some(m) = main {
        let near_y = y + ch >= m.top - thresh && y <= m.bottom + thresh;
        if near_y {
            let x_targets = [m.right, m.left - cw, m.left, m.right - cw];
            if let Some(best) = x_targets
                .into_iter()
                .filter(|t| (x - t).abs() <= thresh)
                .min_by_key(|t| (x - t).abs())
            {
                x = best;
                snapped_x = true;
            }
        }

        let near_x = x + cw >= m.left - thresh && x <= m.right + thresh;
        if near_x {
            let y_targets = [m.top, m.bottom - ch, m.bottom, m.top - ch];
            if let Some(best) = y_targets
                .into_iter()
                .filter(|t| (y - t).abs() <= thresh)
                .min_by_key(|t| (y - t).abs())
            {
                y = best;
                snapped_y = true;
            }
        }
    }

    if let Some(w) = work {
        if !snapped_x {
            let x_targets = [w.left, w.right - cw];
            if let Some(best) = x_targets
                .into_iter()
                .filter(|t| (x - t).abs() <= thresh)
                .min_by_key(|t| (x - t).abs())
            {
                x = best;
            }
        }
        if !snapped_y {
            let y_targets = [w.top, w.bottom - ch];
            if let Some(best) = y_targets
                .into_iter()
                .filter(|t| (y - t).abs() <= thresh)
                .min_by_key(|t| (y - t).abs())
            {
                y = best;
            }
        }
    }

    WinRect {
        left: x,
        top: y,
        right: x + cw,
        bottom: y + ch,
    }
}

/// Вычисляет якорь доккинга, если плавающее окно пристыковано хотя бы к одной грани главного окна.
pub fn compute_dock_anchor(fl: WinRect, main: WinRect, tol: i32) -> Option<DockAnchor> {
    let near_y = fl.bottom >= main.top - tol && fl.top <= main.bottom + tol;
    let near_x = fl.right >= main.left - tol && fl.left <= main.right + tol;
    if !near_x || !near_y {
        return None;
    }

    let edge_x = if (fl.left - main.right).abs() <= tol {
        Some(DockEdgeX::OuterRight)
    } else if (fl.right - main.left).abs() <= tol {
        Some(DockEdgeX::OuterLeft)
    } else if (fl.left - main.left).abs() <= tol {
        Some(DockEdgeX::InnerLeft)
    } else if (fl.right - main.right).abs() <= tol {
        Some(DockEdgeX::InnerRight)
    } else {
        None
    };

    let edge_y = if (fl.top - main.top).abs() <= tol {
        Some(DockEdgeY::InnerTop)
    } else if (fl.bottom - main.bottom).abs() <= tol {
        Some(DockEdgeY::InnerBottom)
    } else if (fl.top - main.bottom).abs() <= tol {
        Some(DockEdgeY::OuterBottom)
    } else if (fl.bottom - main.top).abs() <= tol {
        Some(DockEdgeY::OuterTop)
    } else {
        None
    };

    if edge_x.is_none() && edge_y.is_none() {
        return None;
    }

    Some(DockAnchor {
        x: edge_x.unwrap_or(DockEdgeX::Offset(fl.left - main.left)),
        y: edge_y.unwrap_or(DockEdgeY::Offset(fl.top - main.top)),
    })
}

/// Вычисляет новую позицию плавающего окна после сдвига или ресайза главного окна.
pub fn apply_dock_anchor(anchor: DockAnchor, main: WinRect, cw: i32, ch: i32) -> (i32, i32) {
    let x = match anchor.x {
        DockEdgeX::OuterRight => main.right,
        DockEdgeX::OuterLeft => main.left - cw,
        DockEdgeX::InnerLeft => main.left,
        DockEdgeX::InnerRight => main.right - cw,
        DockEdgeX::Offset(dx) => main.left + dx,
    };
    let y = match anchor.y {
        DockEdgeY::InnerTop => main.top,
        DockEdgeY::InnerBottom => main.bottom - ch,
        DockEdgeY::OuterBottom => main.bottom,
        DockEdgeY::OuterTop => main.top - ch,
        DockEdgeY::Offset(dy) => main.top + dy,
    };
    (x, y)
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::OnceLock;

    use crate::platform_win;

    use super::{normalize_explorer_path, PopupMenuItem};

    const WM_NULL: u32 = 0x0000;
    const MF_STRING: u32 = 0x0000;
    const MF_GRAYED: u32 = 0x0001;
    const MF_CHECKED: u32 = 0x0008;
    const MF_SEPARATOR: u32 = 0x0800;

    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const TPM_NONOTIFY: u32 = 0x0080;
    const TPM_RETURNCMD: u32 = 0x0100;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn CreatePopupMenu() -> isize;
        fn AppendMenuW(
            hmenu: isize,
            u_flags: u32,
            u_id_new_item: usize,
            lp_new_item: *const u16,
        ) -> i32;
        fn DestroyMenu(hmenu: isize) -> i32;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn TrackPopupMenuEx(
            hmenu: isize,
            u_flags: u32,
            x: i32,
            y: i32,
            hwnd: isize,
            lptpm: isize,
        ) -> i32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
        fn LoadLibraryExW(lp_lib_file_name: *const u16, h_file: isize, dw_flags: u32) -> isize;
        fn GetProcAddress(hmodule: isize, lp_proc_name: *const u8) -> *const std::ffi::c_void;
    }

    fn supports_uxtheme_app_mode() -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| unsafe {
            let mut info = RtlOsVersionInfoW {
                dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
                dw_major_version: 0,
                dw_minor_version: 0,
                dw_build_number: 0,
                dw_platform_id: 0,
                sz_csd_version: [0; 128],
            };
            if RtlGetVersion(&mut info) != 0 {
                return false;
            }
            info.dw_major_version > 10
                || (info.dw_major_version == 10 && info.dw_build_number >= 18362)
        })
    }

    /// Показывает нативное контекстное меню Windows в текущей позиции курсора,
    /// привязывая его к указанному окну (или главному окну OPVS).
    pub fn show_popup_menu_for_title(
        exact_title: Option<&str>,
        items: &[PopupMenuItem],
    ) -> Option<u32> {
        let hwnd = match exact_title {
            Some(title) => {
                let h = platform_win::hwnd_by_title(title);
                if h != 0 {
                    h
                } else {
                    platform_win::main_hwnd()
                }
            }
            None => platform_win::main_hwnd(),
        };
        if hwnd == 0 || items.is_empty() {
            return None;
        }
        unsafe {
            let hmenu = CreatePopupMenu();
            if hmenu == 0 {
                return None;
            }
            for item in items {
                match item {
                    PopupMenuItem::Separator => {
                        AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
                    }
                    PopupMenuItem::Action {
                        id,
                        label,
                        checked,
                        enabled,
                    } => {
                        let mut flags = MF_STRING;
                        if *checked {
                            flags |= MF_CHECKED;
                        }
                        if !*enabled {
                            flags |= MF_GRAYED;
                        }
                        let wide: Vec<u16> = OsString::from(label)
                            .encode_wide()
                            .chain(std::iter::once(0))
                            .collect();
                        AppendMenuW(hmenu, flags, *id as usize, wide.as_ptr());
                    }
                }
            }

            let mut pt = Point::default();
            GetCursorPos(&mut pt);
            platform_win::set_popup_menu_active(true);
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenuEx(
                hmenu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                hwnd,
                0,
            );
            platform_win::set_popup_menu_active(false);
            let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
            let _ = DestroyMenu(hmenu);

            if cmd > 0 {
                Some(cmd as u32)
            } else {
                None
            }
        }
    }

    /// Переключает тему нативных Win32 ПКМ-меню (`TrackPopupMenuEx`) на тёмную или светлую
    /// через `uxtheme.dll` (Windows 10 1903+ / Windows 11).
    pub fn set_popup_menu_theme(is_light: bool) {
        if !supports_uxtheme_app_mode() {
            return;
        }
        static UXTHEME: OnceLock<isize> = OnceLock::new();
        let hmod = *UXTHEME.get_or_init(|| unsafe {
            let name: Vec<u16> = "uxtheme.dll\0".encode_utf16().collect();
            let existing = GetModuleHandleW(name.as_ptr());
            if existing != 0 {
                existing
            } else {
                LoadLibraryExW(name.as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32)
            }
        });
        if hmod == 0 {
            return;
        }
        unsafe {
            // Ординалы uxtheme.dll: 135 = SetPreferredAppMode (2=ForceDark, 3=ForceLight), 136 = FlushMenuThemes
            let set_mode_ptr = GetProcAddress(hmod, 135usize as *const u8);
            let flush_ptr = GetProcAddress(hmod, 136usize as *const u8);
            if !set_mode_ptr.is_null() {
                let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 =
                    std::mem::transmute(set_mode_ptr);
                let _ = set_preferred_app_mode(if is_light { 3 } else { 2 });
            }
            if !flush_ptr.is_null() {
                let flush_menu_themes: unsafe extern "system" fn() = std::mem::transmute(flush_ptr);
                flush_menu_themes();
            }
        }
    }

    /// Открывает папку или выделяет файл в Проводнике Windows.
    pub fn reveal_in_explorer(path: &Path) -> bool {
        if path.is_dir() {
            let clean = normalize_explorer_path(path);
            return Command::new("explorer.exe").arg(clean).spawn().is_ok();
        }
        if path.exists() {
            let clean = normalize_explorer_path(path);
            return Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{clean}\""))
                .spawn()
                .is_ok();
        }
        if let Some(parent) = path.parent().filter(|p| p.is_dir()) {
            let clean = normalize_explorer_path(parent);
            return Command::new("explorer.exe").arg(clean).spawn().is_ok();
        }
        false
    }
}

#[cfg(target_os = "windows")]
pub fn install_window_hooks(handlers: WindowHookHandlers) -> anyhow::Result<()> {
    crate::platform_win::install_window_hooks(handlers)
}

#[cfg(target_os = "windows")]
pub fn set_debug_open_flag(open: bool) {
    crate::platform_win::set_debug_open_flag(open);
}

#[cfg(target_os = "windows")]
pub fn set_minimize_to_tray_flag(enabled: bool) {
    crate::platform_win::set_minimize_to_tray_flag(enabled);
}

#[cfg(target_os = "windows")]
pub fn set_popup_attaching(attaching: bool) {
    crate::platform_win::set_popup_attaching(attaching);
}

#[cfg(target_os = "windows")]
pub fn set_keymap(keymap: Keymap) {
    crate::platform_win::set_keymap(keymap);
}

#[cfg(target_os = "windows")]
pub fn set_hotkey_capture_active(active: bool) {
    crate::platform_win::set_hotkey_capture_active(active);
}

#[cfg(target_os = "windows")]
pub fn adjust_text_input_focus(delta: i32) {
    crate::platform_win::adjust_text_input_focus(delta);
}

#[cfg(target_os = "windows")]
pub fn clear_text_input_focus() {
    crate::platform_win::clear_text_input_focus();
}

pub fn set_omnibox_isolated(active: bool) {
    crate::platform_win::set_omnibox_isolated(active);
}

#[cfg(target_os = "windows")]
pub fn update_smtc(snapshot: &SmtcSnapshot) {
    crate::platform_win::update_smtc(snapshot);
}

#[cfg(target_os = "windows")]
pub fn main_hwnd() -> isize {
    crate::platform_win::main_hwnd()
}

#[cfg(target_os = "windows")]
pub fn is_main_window_visible() -> bool {
    crate::platform_win::is_main_window_visible()
}

#[cfg(target_os = "windows")]
pub fn is_main_window_foreground() -> bool {
    crate::platform_win::is_main_window_foreground()
}

#[cfg(target_os = "windows")]
pub fn main_window_rect() -> Option<WinRect> {
    crate::platform_win::main_window_rect()
}

#[cfg(target_os = "windows")]
pub fn main_monitor_work_area() -> Option<WinRect> {
    crate::platform_win::main_monitor_work_area()
}

#[cfg(target_os = "windows")]
pub fn ensure_main_window_frame() {
    crate::platform_win::ensure_main_window_frame();
}

#[cfg(target_os = "windows")]
pub fn is_owned_popup_attached(exact_title: &str) -> bool {
    crate::platform_win::is_owned_popup_attached(exact_title)
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub fn attach_owned_popup(
    exact_title: &str,
    no_activate: bool,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    topmost: bool,
    restore_main_focus: bool,
    layout: OwnedPopupLayout,
) -> bool {
    crate::platform_win::attach_owned_popup(
        exact_title,
        no_activate,
        x,
        y,
        w,
        h,
        topmost,
        restore_main_focus,
        layout,
    )
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub fn show_owned_popup(
    exact_title: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    topmost: bool,
    layout: OwnedPopupLayout,
) -> bool {
    crate::platform_win::show_owned_popup(exact_title, x, y, w, h, topmost, layout)
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub fn sync_owned_popup_bounds(
    exact_title: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    topmost: bool,
    layout: OwnedPopupLayout,
) -> bool {
    crate::platform_win::sync_owned_popup_bounds(exact_title, x, y, w, h, topmost, layout)
}

#[cfg(target_os = "windows")]
pub fn hide_owned_popup(exact_title: &str) {
    crate::platform_win::hide_owned_popup(exact_title);
}

#[cfg(target_os = "windows")]
pub fn hide_all_owned_popups() {
    crate::platform_win::hide_all_owned_popups();
}

#[cfg(target_os = "windows")]
pub fn begin_main_window_drag() -> bool {
    crate::platform_win::begin_main_window_drag()
}

#[cfg(target_os = "windows")]
pub fn begin_window_drag_by_title(exact_title: &str) -> bool {
    crate::platform_win::begin_window_drag_by_title(exact_title)
}

#[cfg(target_os = "windows")]
pub fn attach_floating_window(
    exact_title: &str,
    snap_logical_px: i32,
    resizable: bool,
    on_drop: Option<Box<dyn Fn(Vec<PathBuf>) + Send + Sync + 'static>>,
) -> bool {
    crate::platform_win::attach_floating_window(exact_title, snap_logical_px, resizable, on_drop)
}

#[cfg(target_os = "windows")]
pub fn sync_floating_dock_state(exact_title: &str) {
    crate::platform_win::sync_floating_dock_state(exact_title);
}

#[cfg(target_os = "windows")]
pub fn hide_floating_windows_for_tray(exclude_titles: &[&str]) {
    crate::platform_win::hide_floating_windows_for_tray(exclude_titles);
}

#[cfg(target_os = "windows")]
pub fn restore_floating_windows_from_tray() {
    crate::platform_win::restore_floating_windows_from_tray();
}

#[cfg(target_os = "windows")]
pub fn set_window_opacity_by_title(exact_title: &str, alpha: u8) -> bool {
    crate::platform_win::set_window_opacity_by_title(exact_title, alpha)
}

#[cfg(target_os = "windows")]
pub fn set_window_topmost_by_title(exact_title: &str, topmost: bool) -> bool {
    crate::platform_win::set_window_topmost_by_title(exact_title, topmost)
}

#[cfg(target_os = "windows")]
pub fn show_popup_menu(items: &[PopupMenuItem]) -> Option<u32> {
    imp::show_popup_menu_for_title(None, items)
}

#[cfg(target_os = "windows")]
pub fn show_popup_menu_for_title(
    exact_title: Option<&str>,
    items: &[PopupMenuItem],
) -> Option<u32> {
    imp::show_popup_menu_for_title(exact_title, items)
}

#[cfg(target_os = "windows")]
pub fn set_popup_menu_theme(is_light: bool) {
    imp::set_popup_menu_theme(is_light);
}

#[cfg(target_os = "windows")]
pub fn reveal_in_explorer(path: &Path) -> bool {
    imp::reveal_in_explorer(path)
}

#[cfg(not(target_os = "windows"))]
pub fn install_window_hooks(_handlers: WindowHookHandlers) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn set_debug_open_flag(_open: bool) {}

#[cfg(not(target_os = "windows"))]
pub fn set_minimize_to_tray_flag(_enabled: bool) {}

#[cfg(not(target_os = "windows"))]
pub fn set_popup_attaching(_attaching: bool) {}

#[cfg(not(target_os = "windows"))]
pub fn set_keymap(_keymap: Keymap) {}

#[cfg(not(target_os = "windows"))]
pub fn set_hotkey_capture_active(_active: bool) {}

#[cfg(not(target_os = "windows"))]
pub fn adjust_text_input_focus(_delta: i32) {}

#[cfg(not(windows))]
pub fn clear_text_input_focus() {}

#[cfg(not(windows))]
pub fn set_omnibox_isolated(_active: bool) {}

#[cfg(not(target_os = "windows"))]
pub fn update_smtc(_snapshot: &SmtcSnapshot) {}

#[cfg(not(target_os = "windows"))]
pub fn main_hwnd() -> isize {
    0
}

#[cfg(not(target_os = "windows"))]
pub fn is_main_window_visible() -> bool {
    true
}

#[cfg(not(target_os = "windows"))]
pub fn is_main_window_foreground() -> bool {
    true
}

#[cfg(not(target_os = "windows"))]
pub fn main_window_rect() -> Option<WinRect> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn main_monitor_work_area() -> Option<WinRect> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn ensure_main_window_frame() {}

#[cfg(not(target_os = "windows"))]
pub fn is_owned_popup_attached(_exact_title: &str) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn attach_owned_popup(
    _exact_title: &str,
    _no_activate: bool,
    _x: i32,
    _y: i32,
    _w: i32,
    _h: i32,
    _topmost: bool,
    _restore_main_focus: bool,
    _layout: OwnedPopupLayout,
) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn show_owned_popup(
    _exact_title: &str,
    _x: i32,
    _y: i32,
    _w: i32,
    _h: i32,
    _topmost: bool,
    _layout: OwnedPopupLayout,
) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn sync_owned_popup_bounds(
    _exact_title: &str,
    _x: i32,
    _y: i32,
    _w: i32,
    _h: i32,
    _topmost: bool,
    _layout: OwnedPopupLayout,
) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn hide_owned_popup(_exact_title: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn hide_all_owned_popups() {}

#[cfg(not(target_os = "windows"))]
pub fn begin_main_window_drag() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn begin_window_drag_by_title(_exact_title: &str) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn attach_floating_window(
    _exact_title: &str,
    _snap_logical_px: i32,
    _resizable: bool,
    _on_drop: Option<Box<dyn Fn(Vec<PathBuf>) + Send + Sync + 'static>>,
) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn sync_floating_dock_state(_exact_title: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn hide_floating_windows_for_tray(_exclude_titles: &[&str]) {}

#[cfg(not(target_os = "windows"))]
pub fn restore_floating_windows_from_tray() {}

#[cfg(not(target_os = "windows"))]
pub fn set_window_opacity_by_title(_exact_title: &str, _alpha: u8) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn set_window_topmost_by_title(_exact_title: &str, _topmost: bool) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn show_popup_menu(_items: &[PopupMenuItem]) -> Option<u32> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn show_popup_menu_for_title(
    _exact_title: Option<&str>,
    _items: &[PopupMenuItem],
) -> Option<u32> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn set_popup_menu_theme(_is_light: bool) {}

#[cfg(not(target_os = "windows"))]
pub fn reveal_in_explorer(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        apply_dock_anchor, clamp_rect_to_work_area, compute_dock_anchor,
        compute_followed_popup_rect, normalize_explorer_path, place_floating_in_work_area,
        snap_floating_rect_px, DockAnchor, DockEdgeX, DockEdgeY, OwnedPopupLayout, PopupHAlign,
        WinRect,
    };

    #[test]
    fn explorer_path_strips_verbatim_prefix_and_normalizes_slashes() {
        assert_eq!(
            normalize_explorer_path(Path::new(r"\\?\D:/Music/Album 01/track.flac")),
            r"D:\Music\Album 01\track.flac"
        );
        assert_eq!(
            normalize_explorer_path(Path::new("D:/Media/Series/Episode 01")),
            r"D:\Media\Series\Episode 01"
        );
    }

    #[test]
    fn floating_placement_stays_inside_work_area_on_wide_and_edge_windows() {
        let work = WinRect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1400,
        };

        let m_normal = WinRect {
            left: 100,
            top: 100,
            right: 1300,
            bottom: 800,
        };
        assert_eq!(
            place_floating_in_work_area(m_normal, 525, 700, 75, 18, Some(work)),
            (1300, 175)
        );

        let m_right = WinRect {
            left: 1300,
            top: 100,
            right: 2500,
            bottom: 800,
        };
        assert_eq!(
            place_floating_in_work_area(m_right, 525, 700, 75, 18, Some(work)),
            (775, 175)
        );

        let m_wide = WinRect {
            left: 320,
            top: 80,
            right: 2239,
            bottom: 1306,
        };
        assert_eq!(
            place_floating_in_work_area(m_wide, 525, 700, 75, 18, Some(work)),
            (1696, 155)
        );

        assert_eq!(
            clamp_rect_to_work_area(2400, 1200, 525, 700, work),
            (2035, 700)
        );
    }

    #[test]
    fn snap_magnet_hits_main_and_work_area() {
        let main = WinRect {
            left: 100,
            top: 100,
            right: 1300,
            bottom: 800,
        };
        let work = WinRect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1400,
        };

        let snapped = snap_floating_rect_px(
            WinRect {
                left: 1315,
                top: 112,
                right: 1715,
                bottom: 612,
            },
            Some(main),
            Some(work),
            24,
        );
        assert_eq!(snapped.left, 1300);
        assert_eq!(snapped.top, 100);

        let screen_edge = snap_floating_rect_px(
            WinRect {
                left: 2145,
                top: 14,
                right: 2545,
                bottom: 514,
            },
            Some(main),
            Some(work),
            24,
        );
        assert_eq!(screen_edge.right, 2560);
        assert_eq!(screen_edge.top, 0);
    }

    #[test]
    fn dock_anchor_tracks_main_move_and_resize() {
        let main = WinRect {
            left: 100,
            top: 100,
            right: 1300,
            bottom: 800,
        };
        let fl = WinRect {
            left: 1300,
            top: 160,
            right: 1720,
            bottom: 720,
        };

        let anchor = compute_dock_anchor(fl, main, 4).expect("должен зацепиться за правую грань");
        assert_eq!(
            anchor,
            DockAnchor {
                x: DockEdgeX::OuterRight,
                y: DockEdgeY::Offset(60),
            }
        );

        let moved_resized = WinRect {
            left: 250,
            top: 140,
            right: 1650,
            bottom: 900,
        };
        let (nx, ny) = apply_dock_anchor(anchor, moved_resized, 420, 560);
        assert_eq!((nx, ny), (1650, 200));

        let free = WinRect {
            left: 1600,
            top: 300,
            right: 2020,
            bottom: 860,
        };
        assert_eq!(compute_dock_anchor(free, main, 4), None);
    }

    #[test]
    fn followed_popup_rect_centers_debug_and_clamps_left_toast() {
        let debug_layout = OwnedPopupLayout {
            h_align: PopupHAlign::Center,
            top_margin_px: 80,
            bottom_margin_px: 120,
            max_w_inset_px: 40,
            min_w_px: 420,
            min_h_px: 240,
            target_w_px: 1600,
            target_h_px: 950,
        };

        let shrunk = WinRect {
            left: 200,
            top: 100,
            right: 1100,
            bottom: 760,
        };
        let dr = compute_followed_popup_rect(debug_layout, shrunk, 1460, 700);
        assert_eq!(dr.width(), 900 - 40);
        assert_eq!(dr.left, 200 + 20);
        assert_eq!(dr.top, 180);
        assert_eq!(dr.height(), 660 - 80 - 120);

        let toast_layout = OwnedPopupLayout {
            h_align: PopupHAlign::Left { margin_px: 18 },
            top_margin_px: 80,
            bottom_margin_px: 10,
            max_w_inset_px: 35,
            min_w_px: 220,
            min_h_px: 68,
            target_w_px: 450,
            target_h_px: 68,
        };
        let narrow = WinRect {
            left: 200,
            top: 100,
            right: 600,
            bottom: 700,
        };
        let tr = compute_followed_popup_rect(toast_layout, narrow, 450, 68);
        assert_eq!(tr.left, 218);
        assert_eq!(tr.width(), 400 - 35);
        assert_eq!(tr.height(), 68);
    }
}
