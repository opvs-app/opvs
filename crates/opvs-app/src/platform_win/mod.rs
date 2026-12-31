#![cfg(windows)]

pub mod blur;
mod gpu;
mod input;
mod smtc;
mod window;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use opvs_core::Keymap;
use slint::platform::{Clipboard, EventLoopProxy, Platform, PlatformError, WindowAdapter};
use slint::EventLoopError;
use tracing::{info, warn};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, KillTimer, PostMessageW,
    PostQuitMessage, RegisterClassW, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    GWLP_USERDATA, HWND_MESSAGE, MSG, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_NCDESTROY, WM_TIMER, WNDCLASSW, WNDCLASS_STYLES,
};
use windows::UI::Composition::{Compositor, ContainerVisual};

use crate::win_drop::{OwnedPopupLayout, SmtcSnapshot, WinRect, WindowHookHandlers};
use crate::win_system::taskbar_created_msg;

pub use blur::BlurRegion;
pub use window::WebInputRouter;

use gpu::SharedGpuContext;
use smtc::SmtcController;
use window::{
    get_window_winrect, monitor_info, DropCallback, PlatformShared, ProxyTask, Win32WindowAdapter,
    WindowRole, TIMER_SLINT_ANIM, WM_APP_QUIT_LOOP, WM_APP_WAKE_PROXY,
};

thread_local! {
    static PLATFORM: RefCell<Option<Rc<PlatformShared>>> = const { RefCell::new(None) };
    static COM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

fn with_platform<R>(f: impl FnOnce(&Rc<PlatformShared>) -> R) -> Option<R> {
    PLATFORM.with(|cell| cell.borrow().as_ref().map(f))
}

struct Win32EventLoopProxy {
    msg_hwnd_raw: isize,
    alive: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<ProxyTask>>>,
}

impl EventLoopProxy for Win32EventLoopProxy {
    fn quit_event_loop(&self) -> std::result::Result<(), EventLoopError> {
        if self.msg_hwnd_raw == 0 || !self.alive.load(Ordering::Acquire) {
            return Err(EventLoopError::EventLoopTerminated);
        }
        let hwnd = HWND(self.msg_hwnd_raw as *mut c_void);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err(EventLoopError::EventLoopTerminated);
            }
            PostMessageW(Some(hwnd), WM_APP_QUIT_LOOP, WPARAM(0), LPARAM(0))
                .map_err(|_| EventLoopError::EventLoopTerminated)
        }
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> std::result::Result<(), EventLoopError> {
        if self.msg_hwnd_raw == 0 || !self.alive.load(Ordering::Acquire) {
            return Err(EventLoopError::EventLoopTerminated);
        }
        {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                return Err(EventLoopError::EventLoopTerminated);
            }
            guard.push_back(event);
        }
        let hwnd = HWND(self.msg_hwnd_raw as *mut c_void);
        unsafe {
            if !self.alive.load(Ordering::Acquire) || !IsWindow(Some(hwnd)).as_bool() {
                return Err(EventLoopError::EventLoopTerminated);
            }
            PostMessageW(Some(hwnd), WM_APP_WAKE_PROXY, WPARAM(0), LPARAM(0))
                .map_err(|_| EventLoopError::EventLoopTerminated)
        }
    }
}

struct OpvsWin32Platform {
    start: Instant,
    shared: Weak<PlatformShared>,
}

impl Platform for OpvsWin32Platform {
    fn create_window_adapter(&self) -> std::result::Result<Rc<dyn WindowAdapter>, PlatformError> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| PlatformError::from("OpvsWin32Platform is shut down"))?;
        let is_main = !shared.main_created.replace(true);
        let adapter = Win32WindowAdapter::new(shared, is_main)
            .map_err(|e| PlatformError::from(format!("Win32WindowAdapter::new: {e:#}")))?;
        Ok(adapter as Rc<dyn WindowAdapter>)
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }

    fn run_event_loop(&self) -> std::result::Result<(), PlatformError> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| PlatformError::from("OpvsWin32Platform is shut down"))?;

        shared.drain_proxy_tasks();
        shared.render_all_dirty();

        let mut msg = MSG::default();
        unsafe {
            loop {
                let rc = GetMessageW(&mut msg, None, 0, 0).0;
                if rc <= 0 {
                    if rc < 0 {
                        warn!("GetMessageW returned {rc}, terminating event loop");
                    }
                    break;
                }
                if !shared.quit_requested.get() {
                    slint::platform::update_timers_and_animations();
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        let shared = self.shared.upgrade()?;
        Some(Box::new(Win32EventLoopProxy {
            msg_hwnd_raw: shared.msg_hwnd.0 as isize,
            alive: Arc::clone(&shared.alive),
            queue: Arc::clone(&shared.proxy_queue),
        }))
    }

    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        input::write_clipboard_text(text, clipboard);
    }

    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        input::read_clipboard_text(clipboard)
    }
}

fn ensure_msg_window_class() -> Result<()> {
    static REGISTERED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    let res = REGISTERED.get_or_init(|| unsafe {
        let hmodule = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => return Err(format!("GetModuleHandleW: {e}")),
        };
        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(msg_wnd_proc),
            hInstance: hmodule.into(),
            lpszClassName: w!("OpvsPlatformMsgWindow"),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err("RegisterClassW(OpvsPlatformMsgWindow) returned 0".into());
        }
        Ok(())
    });
    res.as_ref().map_err(|e| anyhow!("{e}")).copied()
}

fn create_message_hwnd() -> Result<HWND> {
    ensure_msg_window_class()?;
    unsafe {
        let hmodule = GetModuleHandleW(None)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("OpvsPlatformMsgWindow"),
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hmodule.into()),
            None,
        )
        .context("CreateWindowExW(HWND_MESSAGE)")
    }
}

unsafe extern "system" fn msg_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut Weak<PlatformShared>;
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    if msg == WM_APP_QUIT_LOOP {
        PostQuitMessage(0);
        return LRESULT(0);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Weak<PlatformShared>;
    if !ptr.is_null() {
        if let Some(shared) = (*ptr).upgrade() {
            match msg {
                WM_APP_WAKE_PROXY => {
                    shared.drain_proxy_tasks();
                    shared.render_all_dirty();
                    return LRESULT(0);
                }
                WM_TIMER if wparam.0 == TIMER_SLINT_ANIM => {
                    let _ = KillTimer(Some(hwnd), TIMER_SLINT_ANIM);
                    shared.render_all_dirty();
                    return LRESULT(0);
                }
                _ => {}
            }
        }
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Инициализирует 4-слойную платформу DirectComposition + wgpu DX12 и регистрирует её в Slint.
/// Должна вызываться один раз на главном UI-потоке до `MainWindow::new()`.
pub fn init_platform() -> Result<()> {
    let com_ok = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok()
    };
    COM_INITIALIZED.with(|c| c.set(com_ok));

    let dq_opts = DispatcherQueueOptions {
        dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_NONE,
    };
    let dispatcher = unsafe { CreateDispatcherQueueController(dq_opts)? };
    let compositor = Compositor::new()?;
    let gpu = Rc::new(SharedGpuContext::new()?);
    let msg_hwnd = create_message_hwnd()?;

    let info_gpu = gpu.adapter.get_info();
    info!(
        adapter = %info_gpu.name,
        backend = ?info_gpu.backend,
        device_type = ?info_gpu.device_type,
        "OpvsWin32Platform initialized (DirectComposition + SkiaWGPU30 DX12)"
    );

    let start = Instant::now();
    let shared = Rc::new(PlatformShared {
        gpu,
        compositor,
        _dispatcher: dispatcher,
        msg_hwnd,
        alive: Arc::new(AtomicBool::new(true)),
        proxy_queue: Arc::new(Mutex::new(VecDeque::new())),
        windows: RefCell::new(Vec::new()),
        main_window: RefCell::new(None),
        handlers: RefCell::new(None),
        web_router: RefCell::new(None),
        before_main_render: RefCell::new(None),
        keymap: RefCell::new(Keymap::default()),
        hotkey_capture_active: Cell::new(false),
        text_input_focus_count: Cell::new(0),
        omnibox_isolated: Cell::new(false),
        smtc: RefCell::new(None),
        minimize_to_tray: Cell::new(false),
        debug_is_open: Cell::new(false),
        popup_menu_active: Cell::new(false),
        attaching_popup: Cell::new(false),
        is_following: Cell::new(false),
        rendering_all: Cell::new(false),
        quit_requested: Cell::new(false),
        main_created: Cell::new(false),
    });

    let weak_box = Box::into_raw(Box::new(Rc::downgrade(&shared)));
    unsafe {
        SetWindowLongPtrW(msg_hwnd, GWLP_USERDATA, weak_box as isize);
    }

    let platform = OpvsWin32Platform {
        start,
        shared: Rc::downgrade(&shared),
    };
    slint::platform::set_platform(Box::new(platform))
        .map_err(|e| anyhow!("slint::platform::set_platform: {e}"))?;

    PLATFORM.with(|cell| {
        *cell.borrow_mut() = Some(shared);
    });
    Ok(())
}

/// Безопасно освобождает окна, DirectComposition-ресурсы и `HWND_MESSAGE`.
/// Вызывать в самом конце `main()` строго ПОСЛЕ `web_host.shutdown()` и `player.shutdown()`.
pub fn shutdown_platform() {
    let shared_opt = PLATFORM.with(|cell| cell.borrow_mut().take());
    if let Some(shared) = shared_opt {
        {
            let mut q = shared.proxy_queue.lock().unwrap_or_else(|e| e.into_inner());
            shared.alive.store(false, Ordering::Release);
            q.clear();
        }
        *shared.smtc.borrow_mut() = None;
        *shared.web_router.borrow_mut() = None;
        *shared.before_main_render.borrow_mut() = None;
        *shared.handlers.borrow_mut() = None;
        shared.shutdown_all_windows();
        if !shared.msg_hwnd.0.is_null() && unsafe { IsWindow(Some(shared.msg_hwnd)).as_bool() } {
            unsafe {
                let ptr = SetWindowLongPtrW(shared.msg_hwnd, GWLP_USERDATA, 0)
                    as *mut Weak<PlatformShared>;
                if !ptr.is_null() {
                    drop(Box::from_raw(ptr));
                }
                let _ = DestroyWindow(shared.msg_hwnd);
            }
        }
        drop(shared);
    }
    if COM_INITIALIZED.with(|c| c.replace(false)) {
        unsafe {
            CoUninitialize();
        }
    }
}

pub fn main_hwnd() -> isize {
    with_platform(|s| s.main_adapter().map(|m| m.hwnd_isize()).unwrap_or(0)).unwrap_or(0)
}

pub fn video_child_hwnd() -> isize {
    with_platform(|s| {
        s.main_adapter()
            .map(|m| m.video_child_hwnd_isize())
            .unwrap_or(0)
    })
    .unwrap_or(0)
}

pub fn web_visual() -> Option<ContainerVisual> {
    with_platform(|s| s.main_adapter().and_then(|m| m.web_visual_clone())).flatten()
}

pub fn set_video_visible(visible: bool) {
    let _ = with_platform(|s| {
        if let Some(m) = s.main_adapter() {
            m.set_video_visible(visible);
        }
    });
}

pub fn set_web_backdrop(visible: bool, rgb: (u8, u8, u8)) {
    let _ = with_platform(|s| {
        if let Some(m) = s.main_adapter() {
            m.set_web_backdrop(visible, rgb);
        }
    });
}

pub fn sync_blur_regions(regions: &[BlurRegion]) {
    let _ = with_platform(|s| {
        if let Some(m) = s.main_adapter() {
            m.sync_blur_regions(regions);
        }
    });
}

pub fn hide_all_blur() {
    let _ = with_platform(|s| {
        if let Some(m) = s.main_adapter() {
            m.hide_all_blur();
        }
    });
}

pub fn set_web_router(router: Option<Box<dyn WebInputRouter>>) {
    let _ = with_platform(|s| {
        *s.web_router.borrow_mut() = router;
    });
}

pub fn set_before_main_render(cb: Option<Box<dyn Fn()>>) {
    let _ = with_platform(|s| {
        *s.before_main_render.borrow_mut() = cb;
    });
}

pub fn hwnd_by_title(exact_title: &str) -> isize {
    with_platform(|s| {
        s.find_by_title(exact_title)
            .map(|w| w.hwnd_isize())
            .unwrap_or(0)
    })
    .unwrap_or(0)
}

pub fn install_window_hooks(handlers: WindowHookHandlers) -> Result<()> {
    let _ = taskbar_created_msg();
    let installed = with_platform(|s| {
        let media_cb = Arc::clone(&handlers.on_media_command);
        *s.handlers.borrow_mut() = Some(handlers);
        let Some(main) = s.main_adapter() else {
            return false;
        };
        match SmtcController::new(main.hwnd_isize(), move |cmd| (media_cb)(cmd)) {
            Ok(ctrl) => *s.smtc.borrow_mut() = Some(ctrl),
            Err(err) => warn!("Windows SMTC unavailable: {err:#}"),
        }
        true
    })
    .unwrap_or(false);
    if !installed {
        bail!("OpvsWin32Platform main window is not initialized");
    }
    Ok(())
}

pub fn set_debug_open_flag(open: bool) {
    let _ = with_platform(|s| s.debug_is_open.set(open));
}

pub fn set_minimize_to_tray_flag(enabled: bool) {
    let _ = with_platform(|s| s.minimize_to_tray.set(enabled));
}

pub fn set_popup_attaching(attaching: bool) {
    let _ = with_platform(|s| s.attaching_popup.set(attaching));
}

pub fn set_keymap(keymap: Keymap) {
    let _ = with_platform(|s| {
        *s.keymap.borrow_mut() = keymap;
    });
}

pub fn set_hotkey_capture_active(active: bool) {
    let _ = with_platform(|s| s.hotkey_capture_active.set(active));
}

pub fn adjust_text_input_focus(delta: i32) {
    let _ = with_platform(|s| {
        let cur = s.text_input_focus_count.get();
        let next = if delta > 0 {
            cur.saturating_add(delta as u32)
        } else {
            cur.saturating_sub(delta.unsigned_abs())
        };
        s.text_input_focus_count.set(next);
    });
}

pub fn clear_text_input_focus() {
    let _ = with_platform(|s| s.text_input_focus_count.set(0));
}

pub fn set_omnibox_isolated(active: bool) {
    let _ = with_platform(|s| s.omnibox_isolated.set(active));
}

pub fn update_smtc(snapshot: &SmtcSnapshot) {
    let _ = with_platform(|s| {
        if let Some(ctrl) = s.smtc.borrow_mut().as_mut() {
            ctrl.update(snapshot);
        }
    });
}

pub fn set_popup_menu_active(active: bool) {
    let _ = with_platform(|s| s.popup_menu_active.set(active));
}

pub fn is_main_window_visible() -> bool {
    with_platform(|s| {
        let Some(m) = s.main_adapter() else {
            return false;
        };
        unsafe { IsWindowVisible(m.hwnd).as_bool() && !IsIconic(m.hwnd).as_bool() }
    })
    .unwrap_or(false)
}

pub fn is_main_window_foreground() -> bool {
    with_platform(|s| {
        let Some(m) = s.main_adapter() else {
            return false;
        };
        let fg = unsafe { GetForegroundWindow() };
        fg == m.hwnd || s.is_owned_popup_hwnd(fg)
    })
    .unwrap_or(false)
}

pub fn main_window_rect() -> Option<WinRect> {
    with_platform(|s| s.main_adapter().and_then(|m| get_window_winrect(m.hwnd))).flatten()
}

pub fn main_monitor_work_area() -> Option<WinRect> {
    with_platform(|s| {
        s.main_adapter()
            .and_then(|m| monitor_info(m.hwnd))
            .map(|mi| WinRect {
                left: mi.rcWork.left,
                top: mi.rcWork.top,
                right: mi.rcWork.right,
                bottom: mi.rcWork.bottom,
            })
    })
    .flatten()
}

pub fn ensure_main_window_frame() {
    let _ = with_platform(|s| {
        if let Some(m) = s.main_adapter() {
            m.ensure_snap_frame();
        }
    });
}

pub fn is_owned_popup_attached(exact_title: &str) -> bool {
    with_platform(|s| {
        s.find_by_title(exact_title).is_some_and(|w| {
            matches!(*w.role.borrow(), WindowRole::OwnedPopup(_))
                && unsafe { IsWindow(Some(w.hwnd)).as_bool() }
        })
    })
    .unwrap_or(false)
}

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
    with_platform(|s| {
        let Some(main) = s.main_adapter() else {
            return false;
        };
        let Some(win) = s.find_by_title(exact_title) else {
            return false;
        };
        win.attach_as_owned_popup(
            main.hwnd,
            no_activate,
            x,
            y,
            w,
            h,
            topmost,
            restore_main_focus,
            layout,
        )
    })
    .unwrap_or(false)
}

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
    with_platform(|s| {
        s.find_by_title(exact_title)
            .is_some_and(|win| win.show_owned_popup(x, y, w, h, topmost, layout))
    })
    .unwrap_or(false)
}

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
    with_platform(|s| {
        s.find_by_title(exact_title)
            .is_some_and(|win| win.sync_owned_popup_bounds(x, y, w, h, topmost, layout))
    })
    .unwrap_or(false)
}

pub fn hide_owned_popup(exact_title: &str) {
    let _ = with_platform(|s| {
        if let Some(win) = s.find_by_title(exact_title) {
            win.hide_native();
        }
    });
}

pub fn hide_all_owned_popups() {
    let _ = with_platform(|s| {
        let list: Vec<Rc<Win32WindowAdapter>> = s.windows.borrow().clone();
        for win in list {
            if matches!(*win.role.borrow(), WindowRole::OwnedPopup(_)) {
                win.hide_native();
            }
        }
    });
}

pub fn begin_main_window_drag() -> bool {
    with_platform(|s| s.main_adapter().is_some_and(|m| m.begin_native_drag())).unwrap_or(false)
}

pub fn begin_window_drag_by_title(exact_title: &str) -> bool {
    with_platform(|s| {
        s.find_by_title(exact_title)
            .is_some_and(|w| w.begin_native_drag())
    })
    .unwrap_or(false)
}

pub fn attach_floating_window(
    exact_title: &str,
    snap_logical_px: i32,
    resizable: bool,
    on_drop: Option<DropCallback>,
) -> bool {
    with_platform(|s| {
        s.find_by_title(exact_title)
            .is_some_and(|w| w.attach_as_floating(snap_logical_px, resizable, on_drop))
    })
    .unwrap_or(false)
}

pub fn sync_floating_dock_state(exact_title: &str) {
    let _ = with_platform(|s| {
        if let Some(w) = s.find_by_title(exact_title) {
            w.refresh_floating_anchor();
        }
    });
}

pub fn hide_floating_windows_for_tray(exclude_titles: &[&str]) {
    let _ = with_platform(|s| {
        let list: Vec<Rc<Win32WindowAdapter>> = s.windows.borrow().clone();
        for win in list {
            let title = win.title.borrow().clone();
            if exclude_titles.iter().any(|t| *t == title) {
                continue;
            }
            let mut should_hide = false;
            if let WindowRole::Floating(ref mut cfg) = *win.role.borrow_mut() {
                if unsafe { IsWindowVisible(win.hwnd).as_bool() } {
                    cfg.hidden_for_tray = true;
                    should_hide = true;
                }
            }
            if should_hide {
                win.hide_native();
            }
        }
    });
}

pub fn restore_floating_windows_from_tray() {
    let _ = with_platform(|s| {
        let list: Vec<Rc<Win32WindowAdapter>> = s.windows.borrow().clone();
        for win in list {
            let mut should_show = false;
            if let WindowRole::Floating(ref mut cfg) = *win.role.borrow_mut() {
                if cfg.hidden_for_tray {
                    cfg.hidden_for_tray = false;
                    should_show = true;
                }
            }
            if should_show {
                win.visible.set(true);
                unsafe {
                    let _ = ShowWindow(win.hwnd, SW_SHOWNOACTIVATE);
                }
                win.request_redraw();
            }
        }
    });
}

pub fn set_window_opacity_by_title(exact_title: &str, alpha: u8) -> bool {
    with_platform(|s| {
        s.find_by_title(exact_title)
            .is_some_and(|w| w.set_opacity(alpha))
    })
    .unwrap_or(false)
}

pub fn set_window_topmost_by_title(exact_title: &str, topmost: bool) -> bool {
    with_platform(|s| {
        s.find_by_title(exact_title)
            .is_some_and(|w| w.set_topmost(topmost))
    })
    .unwrap_or(false)
}
