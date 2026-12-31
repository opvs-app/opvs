#![cfg(windows)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, Context, Result};
use mod_web::WebMouseKind;
use slint::platform::skia_renderer::SkiaWGPU30Renderer;
use slint::platform::{
    PlatformError, PointerEventButton, Renderer, WindowAdapter, WindowEvent, WindowProperties,
};
use slint::wgpu_30::wgpu;
use slint::{
    LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, WindowPosition, WindowSize,
};
use tracing::{error, warn};
use windows::core::{w, Interface, PCWSTR};
use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, GetMonitorInfoW, GetStockObject, InvalidateRect,
    MonitorFromRect, MonitorFromWindow, ScreenToClient, UpdateWindow, ValidateRect, BLACK_BRUSH,
    HBRUSH, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetFocus, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindow, IsWindowVisible,
    IsZoomed, KillTimer, LoadCursorW, PostMessageW, RegisterClassW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, CS_DBLCLKS, CW_USEDEFAULT, GWLP_HWNDPARENT,
    GWLP_USERDATA, GWL_EXSTYLE, GWL_STYLE, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION,
    HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_NOTOPMOST, HWND_TOP,
    HWND_TOPMOST, IDC_ARROW, MA_NOACTIVATE, MINMAXINFO, NCCALCSIZE_PARAMS, SET_WINDOW_POS_FLAGS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNA,
    SW_SHOWNOACTIVATE, WA_INACTIVE, WINDOWPOS, WINDOW_EX_STYLE, WM_ACTIVATE, WM_APP,
    WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_CONTEXTMENU, WM_DPICHANGED, WM_DROPFILES,
    WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_MOVING, WM_NCACTIVATE, WM_NCCALCSIZE,
    WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_WINDOWPOSCHANGED, WM_WINDOWPOSCHANGING,
    WNDCLASSW, WNDCLASS_STYLES, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    WS_DISABLED, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::UI::Color;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{Compositor, ContainerVisual, SpriteVisual};
use windows_numerics::Vector2;

use opvs_core::keymap::{is_media_vk, is_modifier_vk, is_volume_vk};
use opvs_core::{HotkeyAction, KeyCombo, Keymap};

use crate::win_drop::{
    apply_dock_anchor, clamp_rect_to_work_area, compute_dock_anchor, compute_followed_popup_rect,
    snap_floating_rect_px, DockAnchor, HotkeyCaptureResult, MediaCommand, OwnedPopupLayout,
    TextEditAction, TrayClick, WinRect, WindowHookHandlers,
};
use crate::win_system::{
    apply_app_icon_to_hwnd, reinstall_tray_icon_if_active, taskbar_created_msg, WM_TRAYICON,
};

use super::blur::{BlurLayer, BlurRegion};
use super::gpu::{
    configure_surface_checked, create_offscreen_ui_texture, DcompSurfaceTarget, SharedGpuContext,
};
use super::input::{
    apply_system_cursor, is_ctrl_only_down, is_shift_down, is_vk_down, lparam_xy,
    wheel_delta_from_wparam, KeyboardState, IDC_ARROW_ID, VK_A, VK_C, VK_CONTROL, VK_ESCAPE,
    VK_MENU, VK_V, VK_X,
};
use super::smtc::SmtcController;

pub(crate) const WM_APP_WAKE_PROXY: u32 = WM_APP + 2;
pub(crate) const WM_APP_QUIT_LOOP: u32 = WM_APP + 3;
pub(crate) const TIMER_SLINT_ANIM: usize = 101;

const WM_SYSCHAR_MSG: u32 = 0x0106;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
const WM_APPCOMMAND_MSG: u32 = 0x0319;
const APPCOMMAND_MEDIA_NEXTTRACK: u16 = 11;
const APPCOMMAND_MEDIA_PREVIOUSTRACK: u16 = 12;
const APPCOMMAND_MEDIA_STOP: u16 = 13;
const APPCOMMAND_MEDIA_PLAY_PAUSE: u16 = 14;
const APPCOMMAND_MEDIA_PLAY: u16 = 46;
const APPCOMMAND_MEDIA_PAUSE: u16 = 47;
const SIZE_MINIMIZED_CODE: usize = 1;
const SIZE_MAXIMIZED_CODE: usize = 2;
const VK_LBUTTON_CODE: i32 = 0x01;
const VK_F4_CODE: u32 = 0x73;
const KF_ALTDOWN_MASK: isize = 0x2000_0000;
const WVR_REDRAW_CODE: isize = 0x0300;
const RESIZE_BORDER_LOGICAL_PX: i32 = 6;
const DOCK_ANCHOR_TOL_PX: i32 = 4;

pub(crate) type DropCallback = Box<dyn Fn(Vec<PathBuf>) + Send + Sync + 'static>;
pub(crate) type ProxyTask = Box<dyn FnOnce() + Send>;

/// Маршрутизатор ввода между главным окном и WebView2 CompositionController.
pub trait WebInputRouter {
    fn is_web_point(&self, phys_x: i32, phys_y: i32) -> bool;
    fn send_mouse(&self, kind: WebMouseKind, wparam: usize, client_x: i32, client_y: i32);
    fn set_mouse_over(&self, over: bool);
    fn cursor_id(&self) -> u32;
    fn focus_web(&self);
    fn notify_parent_moved(&self);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PointerCapture {
    None,
    Ui,
    Web,
}

#[derive(Clone)]
pub(crate) struct FloatingConfig {
    pub(crate) snap_logical_px: i32,
    pub(crate) resizable: bool,
    pub(crate) dragging: bool,
    pub(crate) hidden_for_tray: bool,
    pub(crate) dock_anchor: Option<DockAnchor>,
    pub(crate) on_drop: Option<Arc<DropCallback>>,
}

#[derive(Clone, Copy)]
pub(crate) struct OwnedPopupConfig {
    pub(crate) no_activate: bool,
    pub(crate) topmost: bool,
    pub(crate) layout: OwnedPopupLayout,
}

#[derive(Clone)]
pub(crate) enum WindowRole {
    Main,
    Plain,
    Floating(FloatingConfig),
    OwnedPopup(OwnedPopupConfig),
}

/// Общее состояние платформы на главном UI STA-потоке.
pub(crate) struct PlatformShared {
    pub(crate) gpu: Rc<SharedGpuContext>,
    pub(crate) compositor: Compositor,
    pub(crate) _dispatcher: DispatcherQueueController,
    pub(crate) msg_hwnd: HWND,
    pub(crate) alive: Arc<AtomicBool>,
    pub(crate) proxy_queue: Arc<Mutex<VecDeque<ProxyTask>>>,
    pub(crate) windows: RefCell<Vec<Rc<Win32WindowAdapter>>>,
    pub(crate) main_window: RefCell<Option<Weak<Win32WindowAdapter>>>,
    pub(crate) handlers: RefCell<Option<WindowHookHandlers>>,
    pub(crate) web_router: RefCell<Option<Box<dyn WebInputRouter>>>,
    pub(crate) before_main_render: RefCell<Option<Box<dyn Fn()>>>,
    pub(crate) keymap: RefCell<Keymap>,
    pub(crate) hotkey_capture_active: Cell<bool>,
    pub(crate) text_input_focus_count: Cell<u32>,
    pub(crate) omnibox_isolated: Cell<bool>,
    pub(crate) smtc: RefCell<Option<SmtcController>>,
    pub(crate) minimize_to_tray: Cell<bool>,
    pub(crate) debug_is_open: Cell<bool>,
    pub(crate) popup_menu_active: Cell<bool>,
    pub(crate) attaching_popup: Cell<bool>,
    pub(crate) is_following: Cell<bool>,
    pub(crate) rendering_all: Cell<bool>,
    pub(crate) quit_requested: Cell<bool>,
    pub(crate) main_created: Cell<bool>,
}

impl PlatformShared {
    pub(crate) fn main_adapter(&self) -> Option<Rc<Win32WindowAdapter>> {
        self.main_window.borrow().as_ref().and_then(|w| w.upgrade())
    }

    pub(crate) fn find_by_title(&self, exact_title: &str) -> Option<Rc<Win32WindowAdapter>> {
        self.windows
            .borrow()
            .iter()
            .find(|w| w.title.borrow().as_str() == exact_title)
            .cloned()
    }

    pub(crate) fn is_owned_popup_hwnd(&self, hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        self.windows
            .borrow()
            .iter()
            .any(|w| w.hwnd == hwnd && matches!(*w.role.borrow(), WindowRole::OwnedPopup(_)))
    }

    pub(crate) fn schedule_slint_timer(&self) {
        if self.quit_requested.get() || self.msg_hwnd.0.is_null() {
            return;
        }
        unsafe {
            match slint::platform::duration_until_next_timer_update() {
                Some(dur) => {
                    let ms = dur.as_millis().clamp(1, 60_000) as u32;
                    let _ = SetTimer(Some(self.msg_hwnd), TIMER_SLINT_ANIM, ms, None);
                }
                None => {
                    let _ = KillTimer(Some(self.msg_hwnd), TIMER_SLINT_ANIM);
                }
            }
        }
    }

    pub(crate) fn drain_proxy_tasks(&self) {
        let tasks: Vec<ProxyTask> = {
            let mut guard = self.proxy_queue.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).collect()
        };
        for task in tasks {
            task();
        }
    }

    pub(crate) fn render_all_dirty(&self) {
        if self.quit_requested.get() || self.rendering_all.replace(true) {
            return;
        }
        slint::platform::update_timers_and_animations();
        let list: Vec<Rc<Win32WindowAdapter>> = self.windows.borrow().clone();
        for win in list {
            win.render_if_dirty_inner(false);
        }
        self.rendering_all.set(false);
        self.schedule_slint_timer();
    }

    pub(crate) fn request_quit(&self) {
        if self.quit_requested.replace(true) {
            return;
        }
        if !self.msg_hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(Some(self.msg_hwnd), TIMER_SLINT_ANIM);
                let _ = PostMessageW(Some(self.msg_hwnd), WM_APP_QUIT_LOOP, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn invoke_before_main_render(&self) {
        if let Ok(guard) = self.before_main_render.try_borrow() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }

    fn follow_owned_popups(&self, main_hwnd: HWND) {
        unsafe {
            if !IsWindowVisible(main_hwnd).as_bool() || IsIconic(main_hwnd).as_bool() {
                return;
            }
        }
        let Some(main_wr) = get_window_winrect(main_hwnd) else {
            return;
        };
        if main_wr.width() < 120 || main_wr.height() < 120 {
            return;
        }

        let updates: Vec<(HWND, WinRect, bool)> = {
            let list = self.windows.borrow();
            list.iter()
                .filter_map(|w| {
                    let WindowRole::OwnedPopup(cfg) = *w.role.borrow() else {
                        return None;
                    };
                    if unsafe { !IsWindowVisible(w.hwnd).as_bool() } {
                        return None;
                    }
                    let cur = get_window_winrect(w.hwnd)?;
                    let target =
                        compute_followed_popup_rect(cfg.layout, main_wr, cur.width(), cur.height());
                    if target == cur {
                        return None;
                    }
                    let size_changed =
                        target.width() != cur.width() || target.height() != cur.height();
                    Some((w.hwnd, target, size_changed))
                })
                .collect()
        };

        for (p_hwnd, target, size_changed) in updates {
            let flags = if size_changed {
                SWP_NOZORDER | SWP_NOACTIVATE
            } else {
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
            };
            unsafe {
                let _ = SetWindowPos(
                    p_hwnd,
                    None,
                    target.left,
                    target.top,
                    target.width().max(1),
                    target.height().max(1),
                    flags,
                );
            }
        }
    }

    fn follow_docked_floating_windows(&self, main_hwnd: HWND) {
        if self.is_following.get() {
            return;
        }
        unsafe {
            if !IsWindowVisible(main_hwnd).as_bool() || IsIconic(main_hwnd).as_bool() {
                return;
            }
        }
        let mut mr = RECT::default();
        if unsafe { GetWindowRect(main_hwnd, &mut mr).is_err() }
            || is_fullscreen_rect(main_hwnd, &mr)
        {
            return;
        }
        let main_wr = rect_to_winrect(mr);

        let moves: Vec<(HWND, i32, i32)> = {
            let list = self.windows.borrow();
            list.iter()
                .filter_map(|w| {
                    let anchor = match &*w.role.borrow() {
                        WindowRole::Floating(cfg) => cfg.dock_anchor?,
                        _ => return None,
                    };
                    if unsafe { !IsWindowVisible(w.hwnd).as_bool() } {
                        return None;
                    }
                    let wr = get_window_winrect(w.hwnd)?;
                    let (raw_x, raw_y) =
                        apply_dock_anchor(anchor, main_wr, wr.width(), wr.height());
                    let cand = RECT {
                        left: raw_x,
                        top: raw_y,
                        right: raw_x + wr.width(),
                        bottom: raw_y + wr.height(),
                    };
                    let (nx, ny) = if let Some(work) = monitor_work_area_for_rect(cand) {
                        clamp_rect_to_work_area(raw_x, raw_y, wr.width(), wr.height(), work)
                    } else {
                        (raw_x, raw_y)
                    };
                    if nx != wr.left || ny != wr.top {
                        Some((w.hwnd, nx, ny))
                    } else {
                        None
                    }
                })
                .collect()
        };

        if moves.is_empty() {
            return;
        }

        self.is_following.set(true);
        for (f_hwnd, nx, ny) in moves {
            unsafe {
                let _ = SetWindowPos(
                    f_hwnd,
                    None,
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        self.is_following.set(false);
    }

    pub(crate) fn shutdown_all_windows(&self) {
        self.request_quit();
        let list: Vec<Rc<Win32WindowAdapter>> = self.windows.borrow_mut().drain(..).collect();
        *self.main_window.borrow_mut() = None;
        for win in list {
            win.shutdown_resources();
        }
    }
}

pub(crate) struct Win32WindowAdapter {
    pub(crate) window: slint::Window,
    pub(crate) renderer: SkiaWGPU30Renderer,
    pub(crate) shared: Rc<PlatformShared>,
    pub(crate) hwnd: HWND,
    pub(crate) is_main: bool,
    pub(crate) title: RefCell<String>,
    pub(crate) role: RefCell<WindowRole>,
    pub(crate) size: Cell<PhysicalSize>,
    pub(crate) scale_factor: Cell<f32>,
    pub(crate) min_logical_size: Cell<LogicalSize>,
    pub(crate) visible: Cell<bool>,
    pub(crate) dirty: Cell<bool>,
    rendering: Cell<bool>,
    dispatching_events: Cell<bool>,
    pending_events: RefCell<VecDeque<WindowEvent>>,
    pub(crate) tracking_mouse: Cell<bool>,
    pub(crate) pointer_over_ui: Cell<bool>,
    pub(crate) pointer_over_web: Cell<bool>,
    capture: Cell<PointerCapture>,
    main_dragging: Cell<bool>,
    last_minimized: Cell<bool>,
    last_maximized: Cell<bool>,
    last_fullscreen: Cell<bool>,
    last_topmost: Cell<bool>,
    syncing_window_state: Cell<bool>,
    mismatch_retries: Cell<u8>,
    saved_before_fs: Cell<Option<(WinRect, bool)>>,
    web_backdrop_visible: Cell<bool>,
    web_backdrop_rgb: Cell<(u8, u8, u8)>,
    keyboard: RefCell<KeyboardState>,
    // DirectComposition / Layer 1..4 ресурсы (строгий порядок освобождения в shutdown_resources)
    gpu_surface: RefCell<Option<DcompSurfaceTarget>>,
    blur_layer: RefCell<Option<BlurLayer>>,
    web_visual: RefCell<Option<ContainerVisual>>,
    web_backdrop: RefCell<Option<SpriteVisual>>,
    root_visual: RefCell<Option<ContainerVisual>>,
    dcomp_target: RefCell<Option<DesktopWindowTarget>>,
    video_child_hwnd: Cell<HWND>,
    destroyed: Cell<bool>,
}

impl Win32WindowAdapter {
    pub(crate) fn new(shared: Rc<PlatformShared>, is_main: bool) -> Result<Rc<Self>> {
        ensure_window_classes()?;
        let init_w = if is_main { 1180 } else { 420 };
        let init_h = if is_main { 700 } else { 320 };
        let hwnd = create_slint_hwnd(is_main, init_w, init_h)?;

        apply_rounded_corners(hwnd);
        if is_main {
            apply_snap_frame_style(hwnd);
            apply_app_icon_to_hwnd(hwnd.0 as isize);
            unsafe {
                DragAcceptFiles(hwnd, true);
            }
        }

        let scale = window_scale_factor(hwnd);
        let mut rc = RECT::default();
        let (cw, ch) = if unsafe { GetClientRect(hwnd, &mut rc).is_ok() } {
            (
                (rc.right - rc.left).max(1) as u32,
                (rc.bottom - rc.top).max(1) as u32,
            )
        } else {
            (init_w as u32, init_h as u32)
        };

        let desktop_interop: ICompositorDesktopInterop = shared.compositor.cast()?;
        let dcomp_target = unsafe { desktop_interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root_visual = shared.compositor.CreateContainerVisual()?;
        root_visual.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        dcomp_target.SetRoot(&root_visual)?;
        let root_children = root_visual.Children()?;

        let (video_child_hwnd, web_backdrop, web_visual, blur_layer) = if is_main {
            let child = create_video_child_hwnd(hwnd, cw as i32, ch as i32)?;

            // Непрозрачная подложка под WebView2: исключает просвет рабочего стола при загрузке
            // или на участках вне web_visual (например, под TopBar в веб-режиме).
            let backdrop = shared.compositor.CreateSpriteVisual()?;
            backdrop.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
            let brush = shared.compositor.CreateColorBrushWithColor(Color {
                A: 255,
                R: 12,
                G: 13,
                B: 18,
            })?;
            backdrop.SetBrush(&brush)?;
            backdrop.SetIsVisible(false)?;
            root_children.InsertAtTop(&backdrop)?;

            // Без RelativeSizeAdjustment: Offset и Size выставляются точно из apply_bounds().
            let web_vis = shared.compositor.CreateContainerVisual()?;
            web_vis.SetSize(Vector2 {
                X: cw as f32,
                Y: ch as f32,
            })?;
            web_vis.SetIsVisible(false)?;
            root_children.InsertAtTop(&web_vis)?;

            let blur = BlurLayer::new(&shared.compositor)?;
            root_children.InsertAtTop(blur.visual())?;
            (child, Some(backdrop), Some(web_vis), Some(blur))
        } else {
            (HWND::default(), None, None, None)
        };

        let renderer = SkiaWGPU30Renderer::new(
            shared.gpu.instance.clone(),
            shared.gpu.adapter.clone(),
            shared.gpu.device.clone(),
            shared.gpu.queue.clone(),
        )
        .map_err(|e| anyhow!("SkiaWGPU30Renderer::new: {e}"))?;

        let adapter = Rc::new_cyclic(|weak| {
            let weak_dyn: Weak<dyn WindowAdapter> = weak.clone();
            Self {
                window: slint::Window::new(weak_dyn),
                renderer,
                shared: Rc::clone(&shared),
                hwnd,
                is_main,
                title: RefCell::new(if is_main {
                    "OPVS".into()
                } else {
                    String::new()
                }),
                role: RefCell::new(if is_main {
                    WindowRole::Main
                } else {
                    WindowRole::Plain
                }),
                size: Cell::new(PhysicalSize::new(cw, ch)),
                scale_factor: Cell::new(scale),
                min_logical_size: Cell::new(LogicalSize::new(
                    if is_main { 380.0 } else { 120.0 },
                    if is_main { 220.0 } else { 48.0 },
                )),
                visible: Cell::new(false),
                dirty: Cell::new(true),
                rendering: Cell::new(false),
                dispatching_events: Cell::new(false),
                pending_events: RefCell::new(VecDeque::with_capacity(8)),
                tracking_mouse: Cell::new(false),
                pointer_over_ui: Cell::new(false),
                pointer_over_web: Cell::new(false),
                capture: Cell::new(PointerCapture::None),
                main_dragging: Cell::new(false),
                last_minimized: Cell::new(false),
                last_maximized: Cell::new(false),
                last_fullscreen: Cell::new(false),
                last_topmost: Cell::new(false),
                syncing_window_state: Cell::new(false),
                mismatch_retries: Cell::new(0),
                saved_before_fs: Cell::new(None),
                web_backdrop_visible: Cell::new(false),
                web_backdrop_rgb: Cell::new((12, 13, 18)),
                keyboard: RefCell::new(KeyboardState::default()),
                gpu_surface: RefCell::new(None),
                blur_layer: RefCell::new(blur_layer),
                web_visual: RefCell::new(web_visual),
                web_backdrop: RefCell::new(web_backdrop),
                root_visual: RefCell::new(Some(root_visual)),
                dcomp_target: RefCell::new(Some(dcomp_target)),
                video_child_hwnd: Cell::new(video_child_hwnd),
                destroyed: Cell::new(false),
            }
        });

        let weak_box = Box::into_raw(Box::new(Rc::downgrade(&adapter)));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, weak_box as isize);
        }

        adapter.dispatch_window_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        adapter.dispatch_window_event(WindowEvent::Resized {
            size: LogicalSize::new(cw as f32 / scale, ch as f32 / scale),
        });

        shared.windows.borrow_mut().push(Rc::clone(&adapter));
        if is_main {
            *shared.main_window.borrow_mut() = Some(Rc::downgrade(&adapter));
        }

        Ok(adapter)
    }

    /// Безопасная доставка событий в Slint с защитой от реентерабельности
    /// (например, когда `ShowWindow(SW_HIDE)` из коллбэка кнопки синхронно шлёт `WM_ACTIVATE`/`WM_KILLFOCUS`).
    pub(crate) fn dispatch_window_event(&self, ev: WindowEvent) {
        if self.destroyed.get() {
            return;
        }
        self.pending_events.borrow_mut().push_back(ev);
        if self.dispatching_events.replace(true) {
            return;
        }
        loop {
            let next = self.pending_events.borrow_mut().pop_front();
            let Some(event) = next else {
                break;
            };
            if self.destroyed.get() {
                self.pending_events.borrow_mut().clear();
                break;
            }
            self.window.dispatch_event(event);
        }
        self.dispatching_events.set(false);
    }

    pub(crate) fn hwnd_isize(&self) -> isize {
        self.hwnd.0 as isize
    }

    pub(crate) fn video_child_hwnd_isize(&self) -> isize {
        self.video_child_hwnd.get().0 as isize
    }

    pub(crate) fn web_visual_clone(&self) -> Option<ContainerVisual> {
        self.web_visual.borrow().clone()
    }

    pub(crate) fn set_video_visible(&self, visible: bool) {
        let child = self.video_child_hwnd.get();
        if !child.0.is_null() {
            unsafe {
                let _ = ShowWindow(child, if visible { SW_SHOWNA } else { SW_HIDE });
                if visible {
                    let _ = InvalidateRect(Some(child), None, true);
                    let _ = UpdateWindow(child);
                }
            }
        }
    }

    pub(crate) fn set_web_backdrop(&self, visible: bool, rgb: (u8, u8, u8)) {
        let Some(backdrop) = self.web_backdrop.borrow().clone() else {
            return;
        };
        if visible && self.web_backdrop_rgb.get() != rgb {
            if let Ok(brush) = self.shared.compositor.CreateColorBrushWithColor(Color {
                A: 255,
                R: rgb.0,
                G: rgb.1,
                B: rgb.2,
            }) {
                let _ = backdrop.SetBrush(&brush);
                self.web_backdrop_rgb.set(rgb);
            }
        }
        if self.web_backdrop_visible.replace(visible) != visible {
            let _ = backdrop.SetIsVisible(visible);
        }
    }

    pub(crate) fn sync_blur_regions(&self, regions: &[BlurRegion]) {
        if let Some(blur) = self.blur_layer.borrow_mut().as_mut() {
            blur.sync_regions(regions);
        }
    }

    pub(crate) fn hide_all_blur(&self) {
        if let Some(blur) = self.blur_layer.borrow_mut().as_mut() {
            blur.hide_all();
        }
    }

    pub(crate) fn set_opacity(&self, alpha: u8) -> bool {
        if let Some(root) = self.root_visual.borrow().as_ref() {
            let norm = (alpha.max(64) as f32) / 255.0;
            return root.SetOpacity(norm).is_ok();
        }
        false
    }

    fn reset_dragging_state(&self) {
        if self.is_main {
            self.main_dragging.set(false);
        } else if let WindowRole::Floating(ref mut cfg) = *self.role.borrow_mut() {
            cfg.dragging = false;
        }
    }

    pub(crate) fn set_topmost(&self, topmost: bool) -> bool {
        self.last_topmost.set(topmost);
        if self.destroyed.get() || self.hwnd.0.is_null() {
            return false;
        }
        if self.last_fullscreen.get() {
            return true;
        }
        let z = if topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(z),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
            .is_ok()
        }
    }

    pub(crate) fn ensure_snap_frame(&self) {
        if self.is_main && !self.destroyed.get() && !self.hwnd.0.is_null() {
            apply_snap_frame_style(self.hwnd);
        }
    }

    pub(crate) fn begin_native_drag(&self) -> bool {
        if !is_lbutton_down() || self.destroyed.get() {
            self.reset_dragging_state();
            return false;
        }
        if self.is_main {
            if self.main_dragging.replace(true) {
                return true;
            }
            let ok = post_native_caption_drag(self.hwnd);
            if !ok {
                self.main_dragging.set(false);
            }
            return ok;
        }
        if let WindowRole::Floating(ref mut cfg) = *self.role.borrow_mut() {
            if cfg.dragging {
                return true;
            }
            cfg.dragging = true;
        }
        let ok = post_native_caption_drag(self.hwnd);
        if !ok {
            if let WindowRole::Floating(ref mut cfg) = *self.role.borrow_mut() {
                cfg.dragging = false;
            }
        }
        ok
    }

    pub(crate) fn attach_as_floating(
        &self,
        snap_logical_px: i32,
        resizable: bool,
        on_drop: Option<DropCallback>,
    ) -> bool {
        if self.destroyed.get() || self.is_main {
            return false;
        }
        apply_rounded_corners(self.hwnd);
        apply_app_icon_to_hwnd(self.hwnd.0 as isize);

        let drop_arc = on_drop.map(Arc::new);
        if drop_arc.is_some() {
            unsafe {
                DragAcceptFiles(self.hwnd, true);
            }
        }

        let prev_drop = match &*self.role.borrow() {
            WindowRole::Floating(old) => old.on_drop.clone(),
            _ => None,
        };
        *self.role.borrow_mut() = WindowRole::Floating(FloatingConfig {
            snap_logical_px,
            resizable,
            dragging: false,
            hidden_for_tray: false,
            dock_anchor: None,
            on_drop: drop_arc.or(prev_drop),
        });
        self.refresh_floating_anchor();
        true
    }

    pub(crate) fn refresh_floating_anchor(&self) {
        let Some(main) = self.shared.main_adapter() else {
            return;
        };
        let (Some(mr), Some(fr)) = (get_window_winrect(main.hwnd), get_window_winrect(self.hwnd))
        else {
            return;
        };
        let anchor = compute_dock_anchor(fr, mr, DOCK_ANCHOR_TOL_PX);
        if let WindowRole::Floating(ref mut cfg) = *self.role.borrow_mut() {
            cfg.dock_anchor = anchor;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_as_owned_popup(
        &self,
        main_hwnd: HWND,
        no_activate: bool,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        topmost: bool,
        restore_main_focus: bool,
        layout: OwnedPopupLayout,
    ) -> bool {
        if self.destroyed.get() || self.is_main || main_hwnd.0.is_null() {
            return false;
        }
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, GWLP_HWNDPARENT, main_hwnd.0 as isize);
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let mut next_ex = (ex & !(WS_EX_APPWINDOW.0 as isize)) | (WS_EX_TOOLWINDOW.0 as isize);
            if no_activate {
                next_ex |= WS_EX_NOACTIVATE.0 as isize;
            } else {
                next_ex &= !(WS_EX_NOACTIVATE.0 as isize);
            }
            if next_ex != ex {
                let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, next_ex);
            }
            apply_rounded_corners(self.hwnd);

            *self.role.borrow_mut() = WindowRole::OwnedPopup(OwnedPopupConfig {
                no_activate,
                topmost,
                layout,
            });
            self.visible.set(true);

            let z = if topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let mut flags = SWP_FRAMECHANGED | SWP_SHOWWINDOW;
            if no_activate {
                flags |= SWP_NOACTIVATE;
            }
            let _ = SetWindowPos(self.hwnd, Some(z), x, y, w.max(1), h.max(1), flags);
            if no_activate {
                if restore_main_focus && GetForegroundWindow() == self.hwnd {
                    let _ = SetForegroundWindow(main_hwnd);
                    let _ = SetFocus(Some(main_hwnd));
                }
            } else {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
        self.request_redraw();
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show_owned_popup(
        &self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        topmost: bool,
        layout: OwnedPopupLayout,
    ) -> bool {
        let (no_activate, prev_topmost) = match &mut *self.role.borrow_mut() {
            WindowRole::OwnedPopup(cfg) => {
                let prev = cfg.topmost;
                cfg.topmost = topmost;
                cfg.layout = layout;
                (cfg.no_activate, prev)
            }
            _ => return false,
        };
        self.visible.set(true);
        self.dirty.set(true);
        unsafe {
            let z = if topmost {
                HWND_TOPMOST
            } else if prev_topmost {
                HWND_NOTOPMOST
            } else {
                HWND_TOP
            };
            let mut flags = SWP_SHOWWINDOW;
            if no_activate {
                flags |= SWP_NOACTIVATE;
            }
            let _ = SetWindowPos(self.hwnd, Some(z), x, y, w.max(1), h.max(1), flags);
            if !no_activate {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
        self.render_if_dirty();
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_owned_popup_bounds(
        &self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        topmost: bool,
        layout: OwnedPopupLayout,
    ) -> bool {
        let z_changed = match &mut *self.role.borrow_mut() {
            WindowRole::OwnedPopup(cfg) => {
                cfg.layout = layout;
                let ch = cfg.topmost != topmost;
                cfg.topmost = topmost;
                ch
            }
            _ => return false,
        };
        let target_w = w.max(1);
        let target_h = h.max(1);
        unsafe {
            if !z_changed {
                if let Some(wr) = get_window_winrect(self.hwnd) {
                    if wr.left == x
                        && wr.top == y
                        && wr.width() == target_w
                        && wr.height() == target_h
                    {
                        return true;
                    }
                }
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    x,
                    y,
                    target_w,
                    target_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            } else {
                let z = if topmost {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                };
                let _ = SetWindowPos(self.hwnd, Some(z), x, y, target_w, target_h, SWP_NOACTIVATE);
            }
        }
        true
    }

    fn release_gpu_surface(&self) {
        if self.is_main || self.rendering.get() {
            return;
        }
        let removed = self.gpu_surface.borrow_mut().take();
        if let Some(target) = removed {
            if let Some(root) = self.root_visual.borrow().as_ref() {
                if let Ok(children) = root.Children() {
                    let _ = children.Remove(&target.visual);
                }
            }
            drop(target);
            let _ = self.shared.gpu.device.poll(wgpu::PollType::Poll);
        }
    }

    pub(crate) fn hide_native(&self) {
        self.visible.set(false);
        self.reset_dragging_state();
        self.tracking_mouse.set(false);
        self.pointer_over_ui.set(false);
        if self.capture.replace(PointerCapture::None) != PointerCapture::None {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        if !self.destroyed.get() && !self.hwnd.0.is_null() {
            unsafe {
                if IsWindow(Some(self.hwnd)).as_bool() && IsWindowVisible(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
        }
        self.release_gpu_surface();
    }

    fn ensure_gpu_surface(&self) -> Result<()> {
        let sz = self.size.get();
        let w = sz.width.max(1);
        let h = sz.height.max(1);

        let mut slot = self.gpu_surface.borrow_mut();
        if let Some(target) = slot.as_mut() {
            target.resize(&self.shared.gpu, w, h)?;
            return Ok(());
        }

        let target = DcompSurfaceTarget::new(&self.shared.gpu, &self.shared.compositor, w, h)?;
        if let Some(root) = self.root_visual.borrow().as_ref() {
            if let Ok(children) = root.Children() {
                let _ = children.InsertAtTop(&target.visual);
            }
        }
        *slot = Some(target);
        Ok(())
    }

    pub(crate) fn render_if_dirty(&self) {
        self.render_if_dirty_inner(true);
    }

    fn render_if_dirty_inner(&self, schedule_timer: bool) {
        if self.destroyed.get() || self.shared.quit_requested.get() {
            return;
        }
        if self.rendering.replace(true) {
            self.dirty.set(true);
            return;
        }

        if !self.visible.get() || unsafe { IsIconic(self.hwnd).as_bool() } {
            self.rendering.set(false);
            if schedule_timer {
                self.shared.schedule_slint_timer();
            }
            return;
        }

        if self.dirty.replace(false) {
            if let Err(err) = self.ensure_gpu_surface() {
                error!("platform_win: ensure_gpu_surface failed: {err:#}");
            } else {
                let mut slot = self.gpu_surface.borrow_mut();
                if let Some(target) = slot.as_mut() {
                    let frame = match target.surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(frame) => Some(frame),
                        wgpu::CurrentSurfaceTexture::Suboptimal(stale) => {
                            drop(stale);
                            if configure_surface_checked(
                                &self.shared.gpu.device,
                                &target.surface,
                                &target.config,
                            )
                            .is_ok()
                            {
                                match target.surface.get_current_texture() {
                                    wgpu::CurrentSurfaceTexture::Success(frame) => Some(frame),
                                    wgpu::CurrentSurfaceTexture::Timeout
                                    | wgpu::CurrentSurfaceTexture::Occluded => {
                                        self.dirty.set(true);
                                        None
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        }
                        wgpu::CurrentSurfaceTexture::Outdated
                        | wgpu::CurrentSurfaceTexture::Lost => {
                            if configure_surface_checked(
                                &self.shared.gpu.device,
                                &target.surface,
                                &target.config,
                            )
                            .is_ok()
                            {
                                self.dirty.set(true);
                                unsafe {
                                    let _ = InvalidateRect(Some(self.hwnd), None, false);
                                }
                            }
                            None
                        }
                        wgpu::CurrentSurfaceTexture::Timeout
                        | wgpu::CurrentSurfaceTexture::Occluded => {
                            self.dirty.set(true);
                            None
                        }
                        _ => None,
                    };

                    if let Some(frame) = frame {
                        let fw = frame.texture.width();
                        let fh = frame.texture.height();
                        if fw != target.render_tex.width() || fh != target.render_tex.height() {
                            let cur_sz = self.size.get();
                            let req_w = cur_sz.width.max(1);
                            let req_h = cur_sz.height.max(1);
                            let retries = self.mismatch_retries.get();
                            drop(frame);
                            if retries < 3 {
                                self.mismatch_retries.set(retries + 1);
                                let mut next_cfg = target.config.clone();
                                next_cfg.width = req_w;
                                next_cfg.height = req_h;
                                let (tex_w, tex_h) = if configure_surface_checked(
                                    &self.shared.gpu.device,
                                    &target.surface,
                                    &next_cfg,
                                )
                                .is_ok()
                                {
                                    target.config = next_cfg;
                                    (req_w, req_h)
                                } else {
                                    (fw.max(1), fh.max(1))
                                };
                                target.render_tex = create_offscreen_ui_texture(
                                    &self.shared.gpu.device,
                                    &self.shared.gpu.queue,
                                    tex_w,
                                    tex_h,
                                    target.config.format,
                                );
                                self.dirty.set(true);
                                unsafe {
                                    let _ = InvalidateRect(Some(self.hwnd), None, false);
                                }
                            } else {
                                warn!(
                                        fw,
                                        fh,
                                        cfg_w = target.config.width,
                                        cfg_h = target.config.height,
                                        "platform_win: swapchain mismatch retry limit reached, syncing render_tex to frame"
                                    );
                                target.render_tex = create_offscreen_ui_texture(
                                    &self.shared.gpu.device,
                                    &self.shared.gpu.queue,
                                    fw.max(1),
                                    fh.max(1),
                                    target.config.format,
                                );
                                self.mismatch_retries.set(0);
                            }
                        } else if let Err(err) = self.renderer.render_to_texture(&target.render_tex)
                        {
                            error!(
                                "platform_win: SkiaWGPU30Renderer::render_to_texture failed: {err}"
                            );
                        } else {
                            self.mismatch_retries.set(0);
                            let mut encoder = self.shared.gpu.device.create_command_encoder(
                                &wgpu::CommandEncoderDescriptor {
                                    label: Some("opvs-ui-blit"),
                                },
                            );
                            encoder.copy_texture_to_texture(
                                wgpu::TexelCopyTextureInfo {
                                    texture: &target.render_tex,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d::ZERO,
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::TexelCopyTextureInfo {
                                    texture: &frame.texture,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d::ZERO,
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::Extent3d {
                                    width: fw,
                                    height: fh,
                                    depth_or_array_layers: 1,
                                },
                            );
                            self.shared
                                .gpu
                                .queue
                                .submit(std::iter::once(encoder.finish()));
                            if self.is_main {
                                self.shared.invoke_before_main_render();
                            }
                            self.shared.gpu.queue.present(frame);
                            let _ = self.shared.gpu.device.poll(wgpu::PollType::Poll);
                        }
                    }
                }
            }
        }

        // Пока в окне есть активные property-анимации Slint (шторки, ховеры, MarqueeText),
        // запрашиваем следующий VSync-кадр (180 Гц через WM_PAINT); в покое — честные 0 draws/s.
        if !self.destroyed.get() && self.visible.get() && self.window.has_active_animations() {
            self.dirty.set(true);
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }

        self.rendering.set(false);
        if schedule_timer {
            self.shared.schedule_slint_timer();
        }
    }

    fn on_client_resized(&self, width: u32, height: u32, scale: f32) {
        if width == 0 || height == 0 {
            return;
        }
        let s = scale.max(0.5);
        let prev_size = self.size.get();
        let prev_scale = self.scale_factor.get();
        let size_changed = prev_size.width != width || prev_size.height != height;
        let scale_changed = (prev_scale - s).abs() > 0.001;

        if self.is_main {
            let child = self.video_child_hwnd.get();
            if !child.0.is_null() {
                unsafe {
                    let _ = SetWindowPos(
                        child,
                        None,
                        0,
                        0,
                        width as i32,
                        height as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }

        if scale_changed {
            self.scale_factor.set(s);
            self.dispatch_window_event(WindowEvent::ScaleFactorChanged { scale_factor: s });
        }
        if size_changed {
            self.size.set(PhysicalSize::new(width, height));
            if !self.rendering.get() {
                if let Some(target) = self.gpu_surface.borrow_mut().as_mut() {
                    if let Err(err) = target.resize(&self.shared.gpu, width, height) {
                        warn!("platform_win: resize configure failed: {err:#}");
                    }
                }
            }
        }
        if size_changed || scale_changed {
            self.dispatch_window_event(WindowEvent::Resized {
                size: LogicalSize::new(width as f32 / s, height as f32 / s),
            });
            self.dirty.set(true);
            if self.rendering.get() {
                unsafe {
                    let _ = InvalidateRect(Some(self.hwnd), None, false);
                }
            } else {
                self.render_if_dirty();
            }
        }
    }

    fn is_web_point(&self, x: i32, y: i32) -> bool {
        if !self.is_main {
            return false;
        }
        self.shared
            .web_router
            .borrow()
            .as_ref()
            .is_some_and(|r| r.is_web_point(x, y))
    }

    fn leave_web_pointer(&self, wparam: usize, x: i32, y: i32) {
        if self.pointer_over_web.replace(false) {
            if let Some(router) = self.shared.web_router.borrow().as_ref() {
                router.set_mouse_over(false);
                router.send_mouse(WebMouseKind::Leave, wparam, x, y);
            }
            apply_system_cursor(IDC_ARROW_ID);
        }
    }

    fn leave_ui_pointer(&self) {
        if self.pointer_over_ui.replace(false) {
            self.dispatch_window_event(WindowEvent::PointerExited);
        }
    }

    fn handle_mouse_move(&self, wparam: usize, x: i32, y: i32) {
        let route_to_web = match self.capture.get() {
            PointerCapture::Ui => false,
            PointerCapture::Web => self.is_main && self.shared.web_router.borrow().is_some(),
            PointerCapture::None => self.is_web_point(x, y),
        };

        if route_to_web {
            self.leave_ui_pointer();
            if let Some(router) = self.shared.web_router.borrow().as_ref() {
                if !self.pointer_over_web.replace(true) {
                    router.set_mouse_over(true);
                    apply_system_cursor(router.cursor_id());
                }
                router.send_mouse(WebMouseKind::Move, wparam, x, y);
            }
        } else {
            self.leave_web_pointer(wparam, x, y);
            self.pointer_over_ui.set(true);
            let s = self.scale_factor.get();
            self.dispatch_window_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x as f32 / s, y as f32 / s),
            });
        }
    }

    fn handle_mouse_button(
        &self,
        wparam: usize,
        x: i32,
        y: i32,
        button: PointerEventButton,
        pressed: bool,
        web_kind: WebMouseKind,
    ) {
        let route_to_web = if pressed {
            self.is_web_point(x, y)
        } else {
            match self.capture.get() {
                PointerCapture::Ui => false,
                PointerCapture::Web => self.is_main && self.shared.web_router.borrow().is_some(),
                PointerCapture::None => self.is_web_point(x, y),
            }
        };

        if pressed && button == PointerEventButton::Left {
            unsafe {
                SetCapture(self.hwnd);
            }
            self.capture.set(if route_to_web {
                PointerCapture::Web
            } else {
                PointerCapture::Ui
            });
        } else if !pressed
            && button == PointerEventButton::Left
            && self.capture.get() != PointerCapture::None
        {
            self.capture.set(PointerCapture::None);
            unsafe {
                let _ = ReleaseCapture();
            }
        }

        if route_to_web {
            self.leave_ui_pointer();
            if let Some(router) = self.shared.web_router.borrow().as_ref() {
                self.pointer_over_web.set(true);
                router.set_mouse_over(true);
                if pressed && button == PointerEventButton::Left {
                    router.focus_web();
                }
                router.send_mouse(web_kind, wparam, x, y);
            }
        } else {
            self.leave_web_pointer(wparam, x, y);
            let no_activate = matches!(
                *self.role.borrow(),
                WindowRole::OwnedPopup(OwnedPopupConfig {
                    no_activate: true,
                    ..
                })
            );
            if pressed && !no_activate && unsafe { GetFocus() != self.hwnd } {
                unsafe {
                    let _ = SetFocus(Some(self.hwnd));
                }
            }
            self.pointer_over_ui.set(true);
            let s = self.scale_factor.get();
            let position = LogicalPosition::new(x as f32 / s, y as f32 / s);
            let ev = if pressed {
                WindowEvent::PointerPressed { position, button }
            } else {
                WindowEvent::PointerReleased { position, button }
            };
            self.dispatch_window_event(ev);
        }
    }

    fn handle_mouse_wheel(&self, wparam: usize, lparam: LPARAM, horizontal: bool) {
        let (sx, sy) = lparam_xy(lparam);
        let mut pt = POINT { x: sx, y: sy };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let delta = wheel_delta_from_wparam(wparam);

        if self.is_web_point(pt.x, pt.y) {
            if let Some(router) = self.shared.web_router.borrow().as_ref() {
                let kind = if horizontal {
                    WebMouseKind::HorizontalWheel(delta)
                } else {
                    WebMouseKind::Wheel(delta)
                };
                router.send_mouse(kind, wparam, pt.x, pt.y);
            }
        } else {
            let s = self.scale_factor.get();
            let px = (delta as f32 / 120.0) * 48.0;
            let (delta_x, delta_y) = if horizontal { (px, 0.0) } else { (0.0, px) };
            self.dispatch_window_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(pt.x as f32 / s, pt.y as f32 / s),
                delta_x,
                delta_y,
            });
        }
    }

    fn apply_fullscreen_transition(&self, want_fs: bool) {
        if self.destroyed.get() || !self.is_main {
            return;
        }
        if want_fs {
            let was_max = unsafe { IsZoomed(self.hwnd).as_bool() };
            let prev_rect = get_window_winrect(self.hwnd).unwrap_or_default();
            self.saved_before_fs.set(Some((prev_rect, was_max)));
            if was_max {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                }
            }
            if let Some(mi) = monitor_info(self.hwnd) {
                let m = mi.rcMonitor;
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOPMOST),
                        m.left,
                        m.top,
                        (m.right - m.left).max(1),
                        (m.bottom - m.top).max(1),
                        SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );
                }
            }
        } else {
            let saved = self.saved_before_fs.take();
            apply_snap_frame_style(self.hwnd);
            let z = if self.last_topmost.get() {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            if let Some((r, was_max)) = saved {
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(z),
                        r.left,
                        r.top,
                        r.width().max(380),
                        r.height().max(220),
                        SWP_FRAMECHANGED,
                    );
                    if was_max {
                        let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
                    }
                }
            } else {
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(z),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED,
                    );
                }
            }
        }
    }

    pub(crate) fn shutdown_resources(&self) {
        if self.destroyed.replace(true) {
            return;
        }
        self.visible.set(false);
        self.pending_events.borrow_mut().clear();

        // Строгий порядок освобождения: GPU Surface -> Blur -> WebVisual -> Backdrop -> Target -> Root -> HWNDs.
        self.gpu_surface.borrow_mut().take();
        self.blur_layer.borrow_mut().take();
        self.web_visual.borrow_mut().take();
        self.web_backdrop.borrow_mut().take();
        self.dcomp_target.borrow_mut().take();
        self.root_visual.borrow_mut().take();

        let child = self.video_child_hwnd.replace(HWND::default());
        if !child.0.is_null() && unsafe { IsWindow(Some(child)).as_bool() } {
            unsafe {
                let _ = DestroyWindow(child);
            }
        }

        if !self.hwnd.0.is_null() && unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            unsafe {
                let ptr =
                    SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0) as *mut Weak<Win32WindowAdapter>;
                if !ptr.is_null() {
                    drop(Box::from_raw(ptr));
                }
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

impl WindowAdapter for Win32WindowAdapter {
    fn window(&self) -> &slint::Window {
        &self.window
    }

    fn size(&self) -> PhysicalSize {
        self.size.get()
    }

    fn set_size(&self, size: WindowSize) {
        if self.destroyed.get() {
            return;
        }
        let phys = size.to_physical(self.scale_factor.get());
        let w = phys.width.max(1);
        let h = phys.height.max(1);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                w as i32,
                h as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.on_client_resized(w, h, self.scale_factor.get());
    }

    fn position(&self) -> Option<PhysicalPosition> {
        let r = get_window_winrect(self.hwnd)?;
        Some(PhysicalPosition::new(r.left, r.top))
    }

    fn set_position(&self, position: WindowPosition) {
        if self.destroyed.get() {
            return;
        }
        let phys = position.to_physical(self.scale_factor.get());
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                phys.x,
                phys.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn set_visible(&self, visible: bool) -> std::result::Result<(), PlatformError> {
        if self.destroyed.get() {
            return Ok(());
        }
        if visible {
            self.visible.set(true);
            let no_activate = matches!(
                *self.role.borrow(),
                WindowRole::OwnedPopup(OwnedPopupConfig {
                    no_activate: true,
                    ..
                })
            );
            let cmd = if no_activate {
                SW_SHOWNOACTIVATE
            } else if self.last_minimized.get() {
                SW_MINIMIZE
            } else {
                SW_SHOW
            };
            unsafe {
                let _ = ShowWindow(self.hwnd, cmd);
            }
            self.dirty.set(true);
            self.render_if_dirty();
        } else {
            self.hide_native();
        }
        Ok(())
    }

    fn request_redraw(&self) {
        if self.destroyed.get() {
            return;
        }
        self.dirty.set(true);
        if self.visible.get() && !self.hwnd.0.is_null() {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }

    fn update_window_properties(&self, properties: WindowProperties<'_>) {
        if self.destroyed.get() {
            return;
        }
        let new_title = properties.title().to_string();
        if !new_title.is_empty() && *self.title.borrow() != new_title {
            *self.title.borrow_mut() = new_title.clone();
            let wide: Vec<u16> = new_title.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                    self.hwnd,
                    PCWSTR(wide.as_ptr()),
                );
            }
        }

        let lc = properties.layout_constraints();
        if let Some(min_sz) = lc.min {
            self.min_logical_size.set(min_sz);
        }

        let want_fs = properties.is_fullscreen();
        if want_fs != self.last_fullscreen.get() {
            self.last_fullscreen.set(want_fs);
            self.apply_fullscreen_transition(want_fs);
        }

        let want_min = properties.is_minimized();
        if want_min != self.last_minimized.get() {
            self.last_minimized.set(want_min);
            if self.visible.get() && !self.syncing_window_state.get() {
                unsafe {
                    let _ = ShowWindow(self.hwnd, if want_min { SW_MINIMIZE } else { SW_RESTORE });
                }
            }
        }

        let want_max = properties.is_maximized();
        if want_max != self.last_maximized.get() && !want_fs {
            self.last_maximized.set(want_max);
            if self.visible.get() && !self.syncing_window_state.get() {
                unsafe {
                    let _ = ShowWindow(self.hwnd, if want_max { SW_MAXIMIZE } else { SW_RESTORE });
                }
            }
        }
    }
}

fn rect_to_winrect(r: RECT) -> WinRect {
    WinRect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn winrect_to_rect(r: WinRect) -> RECT {
    RECT {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

pub(crate) fn get_window_winrect(hwnd: HWND) -> Option<WinRect> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r).is_ok() } {
        Some(rect_to_winrect(r))
    } else {
        None
    }
}

pub(crate) fn monitor_info(hwnd: HWND) -> Option<MONITORINFO> {
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        Some(mi)
    } else {
        None
    }
}

fn monitor_work_area_for_rect(rect: RECT) -> Option<WinRect> {
    let hmon = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        Some(rect_to_winrect(mi.rcWork))
    } else {
        None
    }
}

fn window_scale_factor(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi > 0 {
        dpi as f32 / 96.0
    } else {
        1.0
    }
}

fn dpi_px(hwnd: HWND, logical_px: i32) -> i32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let eff = if dpi == 0 { 96 } else { dpi as i32 };
    ((logical_px * eff) + 48) / 96
}

fn is_lbutton_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_LBUTTON_CODE) as u16 & 0x8000) != 0 }
}

fn is_fullscreen_rect(hwnd: HWND, rect: &RECT) -> bool {
    let Some(mi) = monitor_info(hwnd) else {
        return false;
    };
    rect.left <= mi.rcMonitor.left
        && rect.top <= mi.rcMonitor.top
        && rect.right >= mi.rcMonitor.right
        && rect.bottom >= mi.rcMonitor.bottom
}

fn hit_test_resize_border(hwnd: HWND, lparam: LPARAM) -> Option<isize> {
    if unsafe { IsZoomed(hwnd).as_bool() } {
        return None;
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).is_err() } || is_fullscreen_rect(hwnd, &rect) {
        return None;
    }
    let border = dpi_px(hwnd, RESIZE_BORDER_LOGICAL_PX).max(5);
    let (x, y) = lparam_xy(lparam);
    let left = x >= rect.left && x < rect.left + border;
    let right = x <= rect.right && x > rect.right - border;
    let top = y >= rect.top && y < rect.top + border;
    let bottom = y <= rect.bottom && y > rect.bottom - border;

    match (top, bottom, left, right) {
        (true, _, true, _) => Some(HTTOPLEFT as isize),
        (true, _, _, true) => Some(HTTOPRIGHT as isize),
        (_, true, true, _) => Some(HTBOTTOMLEFT as isize),
        (_, true, _, true) => Some(HTBOTTOMRIGHT as isize),
        (_, _, true, _) => Some(HTLEFT as isize),
        (_, _, _, true) => Some(HTRIGHT as isize),
        (true, _, _, _) => Some(HTTOP as isize),
        (_, true, _, _) => Some(HTBOTTOM as isize),
        _ => None,
    }
}

fn pack_point(pt: POINT) -> LPARAM {
    let raw = ((((pt.y as i16) as u16 as u32) << 16) | ((pt.x as i16) as u16 as u32)) as isize;
    LPARAM(raw)
}

fn post_native_caption_drag(hwnd: HWND) -> bool {
    if hwnd.0.is_null() || !is_lbutton_down() {
        return false;
    }
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt).is_err() } {
        return false;
    }
    unsafe {
        let _ = ReleaseCapture();
        PostMessageW(
            Some(hwnd),
            WM_NCLBUTTONDOWN,
            WPARAM(HTCAPTION as usize),
            pack_point(pt),
        )
        .is_ok()
    }
}

fn synthesize_lbutton_up(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = ScreenToClient(hwnd, &mut pt);
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), pack_point(pt));
    }
}

fn apply_rounded_corners(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    let pref = DWMWCP_ROUND;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
}

fn apply_snap_frame_style(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let add = (WS_CLIPCHILDREN
            | WS_CAPTION
            | WS_SYSMENU
            | WS_THICKFRAME
            | WS_MAXIMIZEBOX
            | WS_MINIMIZEBOX)
            .0 as isize;
        let next_style = (style & !(WS_POPUP.0 as isize)) | add;
        if next_style != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, next_style);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        apply_rounded_corners(hwnd);
    }
}

unsafe fn extract_drop_files(wparam: WPARAM) -> Vec<PathBuf> {
    let hdrop = HDROP(wparam.0 as *mut c_void);
    let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
    let mut paths = Vec::with_capacity(count as usize);
    for i in 0..count {
        let len = DragQueryFileW(hdrop, i, None);
        if len > 0 {
            let mut buf = vec![0u16; len as usize + 1];
            let written = DragQueryFileW(hdrop, i, Some(&mut buf));
            if written > 0 {
                let os = OsString::from_wide(&buf[..written as usize]);
                paths.push(PathBuf::from(os));
            }
        }
    }
    DragFinish(hdrop);
    paths
}

fn ensure_window_classes() -> Result<()> {
    static REGISTERED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    let res = REGISTERED.get_or_init(|| unsafe {
        let hmodule = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => return Err(format!("GetModuleHandleW: {e}")),
        };
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

        let wc_main = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_wnd_proc),
            hInstance: hmodule.into(),
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszClassName: w!("OpvsDcompWindow"),
            ..Default::default()
        };
        if RegisterClassW(&wc_main) == 0 {
            return Err("RegisterClassW(OpvsDcompWindow) returned 0".into());
        }

        let wc_child = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(video_child_wnd_proc),
            hInstance: hmodule.into(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: w!("OpvsMpvVideoChild"),
            ..Default::default()
        };
        if RegisterClassW(&wc_child) == 0 {
            return Err("RegisterClassW(OpvsMpvVideoChild) returned 0".into());
        }

        Ok(())
    });

    res.as_ref().map_err(|e| anyhow!("{e}")).copied()
}

fn create_slint_hwnd(is_main: bool, width: i32, height: i32) -> Result<HWND> {
    unsafe {
        let hmodule = GetModuleHandleW(None)?;
        let (style, ex_style, title) = if is_main {
            (
                WS_CLIPCHILDREN
                    | WS_CAPTION
                    | WS_SYSMENU
                    | WS_THICKFRAME
                    | WS_MAXIMIZEBOX
                    | WS_MINIMIZEBOX,
                WINDOW_EX_STYLE(0),
                w!("OPVS"),
            )
        } else {
            (WS_POPUP | WS_CLIPCHILDREN, WINDOW_EX_STYLE(0), w!(""))
        };
        CreateWindowExW(
            ex_style,
            w!("OpvsDcompWindow"),
            title,
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width.max(1),
            height.max(1),
            None,
            None,
            Some(hmodule.into()),
            None,
        )
        .context("CreateWindowExW(OpvsDcompWindow)")
    }
}

fn create_video_child_hwnd(parent: HWND, width: i32, height: i32) -> Result<HWND> {
    unsafe {
        let hmodule = GetModuleHandleW(None)?;
        // WS_DISABLED: весь ввод проходит сквозь видео-слой в родительское окно без перехвата.
        let style = WS_CHILD | WS_CLIPSIBLINGS | WS_DISABLED;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("OpvsMpvVideoChild"),
            w!(""),
            style,
            0,
            0,
            width.max(1),
            height.max(1),
            Some(parent),
            None,
            Some(hmodule.into()),
            None,
        )
        .context("CreateWindowExW(OpvsMpvVideoChild)")
    }
}

unsafe extern "system" fn video_child_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = RECT::default();
            if !hdc.0.is_null() && GetClientRect(hwnd, &mut rc).is_ok() {
                let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                let _ = FillRect(hdc, &rc, brush);
            }
            LRESULT(1)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.0.is_null() {
                let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                let _ = FillRect(hdc, &ps.rcPaint, brush);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn lookup_adapter(hwnd: HWND) -> Option<Rc<Win32WindowAdapter>> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Weak<Win32WindowAdapter>;
    if ptr.is_null() {
        return None;
    }
    (*ptr).upgrade()
}

unsafe extern "system" fn window_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut Weak<Win32WindowAdapter>;
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }

    let Some(win) = lookup_adapter(hwnd) else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };

    let tb_msg = taskbar_created_msg();
    if win.is_main && tb_msg != 0 && msg == tb_msg {
        reinstall_tray_icon_if_active(hwnd.0 as isize, "OPVS");
    }

    match msg {
        WM_TRAYICON if win.is_main => {
            let mouse_msg = (lparam.0 as u32) & 0xFFFF;
            let click = match mouse_msg {
                WM_LBUTTONUP => Some(TrayClick::Left),
                WM_RBUTTONUP | WM_CONTEXTMENU => Some(TrayClick::Right),
                _ => None,
            };
            if let Some(c) = click {
                if let Some(h) = win.shared.handlers.borrow().as_ref() {
                    (h.on_tray_click)(c);
                }
            }
            return LRESULT(0);
        }

        WM_PAINT => {
            // Снимаем флаг валидации ДО рендера, чтобы InvalidateRect от активной анимации не стёрся.
            let _ = ValidateRect(Some(hwnd), None);
            win.render_if_dirty();
            return LRESULT(0);
        }

        WM_CLOSE => {
            if win.is_main {
                if win.shared.minimize_to_tray.get() {
                    if let Some(h) = win.shared.handlers.borrow().as_ref() {
                        (h.on_close_to_tray)();
                    }
                    return LRESULT(0);
                }
                // Не уничтожаем HWND прямо здесь: выходим из event loop, чтобы main()
                // сначала штатно погасил WebView2 и libmpv, а затем освободил HWND/DComp.
                win.hide_native();
                win.shared.request_quit();
                return LRESULT(0);
            }
            let is_popup = matches!(*win.role.borrow(), WindowRole::OwnedPopup(_));
            if is_popup {
                let title = win.title.borrow().clone();
                if let Some(h) = win.shared.handlers.borrow().as_ref() {
                    (h.on_popup_close_requested)(title);
                }
                return LRESULT(0);
            }
            win.dispatch_window_event(WindowEvent::CloseRequested);
            return LRESULT(0);
        }

        WM_MOUSEACTIVATE => {
            if matches!(
                *win.role.borrow(),
                WindowRole::OwnedPopup(OwnedPopupConfig {
                    no_activate: true,
                    ..
                })
            ) {
                return LRESULT(MA_NOACTIVATE as isize);
            }
        }

        WM_ACTIVATE => {
            let state = (wparam.0 & 0xFFFF) as u32;
            let active = state != WA_INACTIVE;
            win.dispatch_window_event(WindowEvent::WindowActiveChanged(active));
            if win.is_main
                && !active
                && !win.shared.popup_menu_active.get()
                && !win.shared.attaching_popup.get()
            {
                let target = HWND(lparam.0 as *mut c_void);
                let activated_own = win.shared.is_owned_popup_hwnd(target);
                if let Some(h) = win.shared.handlers.borrow().as_ref() {
                    (h.on_main_deactivated)(activated_own);
                }
            }
        }

        WM_KILLFOCUS => {
            win.reset_dragging_state();
            let released = win.keyboard.borrow_mut().release_all();
            for ev in released {
                win.dispatch_window_event(ev);
            }
            if win.shared.hotkey_capture_active.replace(false) {
                if let Some(h) = win.shared.handlers.borrow().as_ref() {
                    (h.on_hotkey_captured)(HotkeyCaptureResult::Cancelled);
                }
            }
            if win.is_main
                && !win.shared.popup_menu_active.get()
                && !win.shared.attaching_popup.get()
            {
                let target = HWND(wparam.0 as *mut c_void);
                if target != hwnd && !win.shared.is_owned_popup_hwnd(target) {
                    if let Some(h) = win.shared.handlers.borrow().as_ref() {
                        (h.on_main_deactivated)(false);
                    }
                }
            }
        }

        WM_CAPTURECHANGED => {
            win.capture.set(PointerCapture::None);
            if !is_lbutton_down() {
                win.reset_dragging_state();
            }
        }

        WM_NCACTIVATE if win.is_main => {
            if !IsIconic(hwnd).as_bool() {
                return DefWindowProcW(hwnd, msg, wparam, LPARAM(-1));
            }
        }

        WM_NCCALCSIZE if win.is_main => {
            if wparam.0 != 0 {
                if IsZoomed(hwnd).as_bool() {
                    if let Some(mi) = monitor_info(hwnd) {
                        let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                        params.rgrc[0] = mi.rcWork;
                    }
                }
                return LRESULT(WVR_REDRAW_CODE);
            }
            return LRESULT(0);
        }

        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                let s = win.scale_factor.get();
                let min_sz = win.min_logical_size.get();
                mmi.ptMinTrackSize.x = (min_sz.width * s).round().max(80.0) as i32;
                mmi.ptMinTrackSize.y = (min_sz.height * s).round().max(48.0) as i32;
                if win.is_main {
                    if let Some(mi) = monitor_info(hwnd) {
                        mmi.ptMaxPosition.x = mi.rcWork.left - mi.rcMonitor.left;
                        mmi.ptMaxPosition.y = mi.rcWork.top - mi.rcMonitor.top;
                        mmi.ptMaxSize.x = mi.rcWork.right - mi.rcWork.left;
                        mmi.ptMaxSize.y = mi.rcWork.bottom - mi.rcWork.top;
                    }
                }
                return LRESULT(0);
            }
        }

        WM_NCHITTEST => {
            let can_resize = win.is_main
                || matches!(
                    *win.role.borrow(),
                    WindowRole::Floating(FloatingConfig {
                        resizable: true,
                        ..
                    })
                );
            if can_resize {
                if let Some(code) = hit_test_resize_border(hwnd, lparam) {
                    return LRESULT(code);
                }
            }
        }

        WM_WINDOWPOSCHANGING => {
            if lparam.0 != 0 {
                let wp = &mut *(lparam.0 as *mut WINDOWPOS);
                if (wp.flags & SWP_NOSIZE) == SET_WINDOW_POS_FLAGS(0) {
                    wp.flags |= SWP_NOCOPYBITS;
                }
            }
        }

        WM_WINDOWPOSCHANGED => {
            let res = DefWindowProcW(hwnd, msg, wparam, lparam);
            if win.is_main {
                win.shared.follow_docked_floating_windows(hwnd);
                win.shared.follow_owned_popups(hwnd);
            }
            return res;
        }

        WM_MOVE => {
            if win.is_main {
                if let Some(router) = win.shared.web_router.borrow().as_ref() {
                    router.notify_parent_moved();
                }
            }
            return LRESULT(0);
        }

        WM_MOVING => {
            let snap_logical = match &*win.role.borrow() {
                WindowRole::Floating(cfg) => cfg.snap_logical_px,
                _ => 0,
            };
            if lparam.0 != 0 && snap_logical > 0 {
                let rect = &mut *(lparam.0 as *mut RECT);
                let main_wr = win.shared.main_adapter().and_then(|m| {
                    if !IsIconic(m.hwnd).as_bool() {
                        get_window_winrect(m.hwnd)
                    } else {
                        None
                    }
                });
                let work_wr = monitor_info(hwnd).map(|mi| rect_to_winrect(mi.rcWork));
                let thresh = dpi_px(hwnd, snap_logical).max(8);
                let snapped =
                    snap_floating_rect_px(rect_to_winrect(*rect), main_wr, work_wr, thresh);
                *rect = winrect_to_rect(snapped);
            }
        }

        WM_NCLBUTTONDOWN if wparam.0 == HTCAPTION as usize => {
            if win.is_main {
                let was_dragging = win.main_dragging.get();
                if !is_lbutton_down() {
                    win.main_dragging.set(false);
                    if was_dragging {
                        synthesize_lbutton_up(hwnd);
                    }
                    return LRESULT(0);
                }
                let res = DefWindowProcW(hwnd, msg, wparam, lparam);
                win.main_dragging.set(false);
                if was_dragging {
                    synthesize_lbutton_up(hwnd);
                }
                return res;
            }
            let was_dragging = matches!(
                *win.role.borrow(),
                WindowRole::Floating(FloatingConfig { dragging: true, .. })
            );
            if !is_lbutton_down() {
                if let WindowRole::Floating(ref mut cfg) = *win.role.borrow_mut() {
                    cfg.dragging = false;
                }
                if was_dragging {
                    synthesize_lbutton_up(hwnd);
                }
                return LRESULT(0);
            }
            let res = DefWindowProcW(hwnd, msg, wparam, lparam);
            if let WindowRole::Floating(ref mut cfg) = *win.role.borrow_mut() {
                cfg.dragging = false;
            }
            win.refresh_floating_anchor();
            if was_dragging {
                synthesize_lbutton_up(hwnd);
            }
            return res;
        }

        WM_EXITSIZEMOVE => {
            if win.is_main {
                win.main_dragging.set(false);
            } else {
                if let WindowRole::Floating(ref mut cfg) = *win.role.borrow_mut() {
                    cfg.dragging = false;
                }
                win.refresh_floating_anchor();
            }
        }

        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let new_scale = if new_dpi > 0 {
                new_dpi as f32 / 96.0
            } else {
                window_scale_factor(hwnd)
            };
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let r = *suggested;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    (r.right - r.left).max(1),
                    (r.bottom - r.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let mut rc = RECT::default();
            if GetClientRect(hwnd, &mut rc).is_ok() {
                let w = (rc.right - rc.left).max(0) as u32;
                let h = (rc.bottom - rc.top).max(0) as u32;
                if w > 0 && h > 0 {
                    win.on_client_resized(w, h, new_scale);
                }
            }
            return LRESULT(0);
        }

        WM_SIZE => {
            let min_now = wparam.0 == SIZE_MINIMIZED_CODE;
            let max_now = wparam.0 == SIZE_MAXIMIZED_CODE;
            let was_minimized = win.last_minimized.replace(min_now);
            win.last_maximized.set(max_now);
            if !win.syncing_window_state.get() {
                win.syncing_window_state.set(true);
                if win.window.is_minimized() != min_now {
                    win.window.set_minimized(min_now);
                }
                if !min_now && !win.last_fullscreen.get() && win.window.is_maximized() != max_now {
                    win.window.set_maximized(max_now);
                }
                win.syncing_window_state.set(false);
            }
            if min_now {
                if win.is_main {
                    if let Some(h) = win.shared.handlers.borrow().as_ref() {
                        (h.on_minimized)();
                    }
                }
                return LRESULT(0);
            }
            let mut rc = RECT::default();
            if GetClientRect(hwnd, &mut rc).is_ok() {
                let w = (rc.right - rc.left).max(0) as u32;
                let h = (rc.bottom - rc.top).max(0) as u32;
                if w > 0 && h > 0 {
                    win.on_client_resized(w, h, window_scale_factor(hwnd));
                }
            }
            if was_minimized {
                win.dirty.set(true);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }

        WM_SETCURSOR => {
            if (lparam.0 as usize & 0xFFFF) == HTCLIENT as usize && win.pointer_over_web.get() {
                if let Some(router) = win.shared.web_router.borrow().as_ref() {
                    apply_system_cursor(router.cursor_id());
                    return LRESULT(1);
                }
            }
        }

        WM_MOUSEMOVE => {
            if !win.tracking_mouse.get() {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    win.tracking_mouse.set(true);
                }
            }
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_move(wparam.0, x, y);
            return LRESULT(0);
        }

        WM_MOUSELEAVE_MSG => {
            win.tracking_mouse.set(false);
            win.leave_ui_pointer();
            win.leave_web_pointer(0, 0, 0);
            return LRESULT(0);
        }

        WM_LBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Left,
                true,
                WebMouseKind::LeftDown,
            );
            return LRESULT(0);
        }

        WM_LBUTTONUP => {
            win.reset_dragging_state();
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Left,
                false,
                WebMouseKind::LeftUp,
            );
            return LRESULT(0);
        }

        WM_LBUTTONDBLCLK => {
            let (x, y) = lparam_xy(lparam);
            if win.is_web_point(x, y) {
                if let Some(router) = win.shared.web_router.borrow().as_ref() {
                    router.send_mouse(WebMouseKind::LeftDoubleClick, wparam.0, x, y);
                }
                return LRESULT(0);
            }
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Left,
                true,
                WebMouseKind::LeftDown,
            );
            return LRESULT(0);
        }

        WM_RBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Right,
                true,
                WebMouseKind::RightDown,
            );
            return LRESULT(0);
        }

        WM_RBUTTONUP => {
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Right,
                false,
                WebMouseKind::RightUp,
            );
            return LRESULT(0);
        }

        WM_MBUTTONDOWN => {
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Middle,
                true,
                WebMouseKind::MiddleDown,
            );
            return LRESULT(0);
        }

        WM_MBUTTONUP => {
            let (x, y) = lparam_xy(lparam);
            win.handle_mouse_button(
                wparam.0,
                x,
                y,
                PointerEventButton::Middle,
                false,
                WebMouseKind::MiddleUp,
            );
            return LRESULT(0);
        }

        WM_MOUSEWHEEL => {
            win.handle_mouse_wheel(wparam.0, lparam, false);
            return LRESULT(0);
        }

        WM_MOUSEHWHEEL => {
            win.handle_mouse_wheel(wparam.0, lparam, true);
            return LRESULT(0);
        }

        WM_APPCOMMAND_MSG => {
            if !win.shared.hotkey_capture_active.get() {
                let cmd_code = (((lparam.0 as usize) >> 16) & 0x0FFF) as u16;
                let media_cmd = match cmd_code {
                    APPCOMMAND_MEDIA_NEXTTRACK => Some(MediaCommand::Next),
                    APPCOMMAND_MEDIA_PREVIOUSTRACK => Some(MediaCommand::Previous),
                    APPCOMMAND_MEDIA_STOP => Some(MediaCommand::Stop),
                    APPCOMMAND_MEDIA_PLAY_PAUSE => Some(MediaCommand::PlayPause),
                    APPCOMMAND_MEDIA_PLAY => Some(MediaCommand::Play),
                    APPCOMMAND_MEDIA_PAUSE => Some(MediaCommand::Pause),
                    _ => None,
                };
                if let Some(cmd) = media_cmd {
                    if let Some(h) = win.shared.handlers.borrow().as_ref() {
                        (h.on_media_command)(cmd);
                    }
                    return LRESULT(1);
                }
            }
        }

        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam.0 as u32;
            let is_repeat = (lparam.0 & 0x4000_0000) != 0;
            let ctrl = is_vk_down(VK_CONTROL);
            let alt = is_vk_down(VK_MENU) || (lparam.0 & KF_ALTDOWN_MASK) != 0;
            let shift = is_shift_down();

            // Системная громкость (Fn+VolUp/Down/Mute) всегда уходит в ОС.
            if is_volume_vk(vk) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            if msg == WM_SYSKEYDOWN && !is_repeat && vk == VK_F4_CODE && alt && !ctrl && !shift {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }

            // Режим записи нового бинда в Настройках: перехватываем любую клавишу клавиатуры.
            if win.shared.hotkey_capture_active.get() {
                if is_modifier_vk(vk) {
                    return LRESULT(0);
                }
                if !is_repeat {
                    let result = if vk == VK_ESCAPE && !ctrl && !alt && !shift {
                        Some(HotkeyCaptureResult::Cancelled)
                    } else {
                        let combo = KeyCombo::new(vk, ctrl, alt, shift);
                        combo
                            .is_valid_binding()
                            .then_some(HotkeyCaptureResult::Captured(combo))
                    };
                    if let Some(res) = result {
                        win.shared.hotkey_capture_active.set(false);
                        win.keyboard.borrow_mut().suppress_char_for(vk);
                        if let Some(h) = win.shared.handlers.borrow().as_ref() {
                            (h.on_hotkey_captured)(res);
                        }
                    }
                }
                return LRESULT(0);
            }

            if !is_repeat && vk == VK_ESCAPE && win.shared.debug_is_open.get() {
                if let Some(h) = win.shared.handlers.borrow().as_ref() {
                    (h.on_hotkey)(HotkeyAction::ToggleDebug);
                }
                return LRESULT(0);
            }

            let typing =
                win.shared.text_input_focus_count.get() > 0 || win.shared.omnibox_isolated.get();
            if win.is_main && typing && msg == WM_KEYDOWN && is_ctrl_only_down() {
                let act = match vk {
                    VK_A => Some(TextEditAction::SelectAll),
                    VK_C => Some(TextEditAction::Copy),
                    VK_V => Some(TextEditAction::Paste),
                    VK_X => Some(TextEditAction::Cut),
                    _ => None,
                };
                if let Some(action) = act {
                    if !is_repeat {
                        if let Some(h) = win.shared.handlers.borrow().as_ref() {
                            (h.on_text_edit)(action);
                        }
                    }
                    win.keyboard.borrow_mut().suppress_char_for(vk);
                    return LRESULT(0);
                }
            }

            let matched_action = win.shared.keymap.borrow().match_key(vk, ctrl, alt, shift);
            if let Some(action) = matched_action {
                let combo = KeyCombo::new(vk, ctrl, alt, shift);
                if !typing || combo.is_safe_while_typing() {
                    if !is_repeat || action.allows_repeat() {
                        if let Some(h) = win.shared.handlers.borrow().as_ref() {
                            (h.on_hotkey)(action);
                        }
                    }
                    win.keyboard.borrow_mut().suppress_char_for(vk);
                    return LRESULT(0);
                }
            }

            // Непереназначенные аппаратные медиа-клавиши отдаём в DefWindowProcW -> WM_APPCOMMAND / SMTC.
            if is_media_vk(vk) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            // Непереназначенные Alt-комбинации отдаём в ОС (например Alt+Space).
            if msg == WM_SYSKEYDOWN && alt && !ctrl {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            let ev = win
                .keyboard
                .borrow_mut()
                .on_key_down(vk, is_repeat, ctrl, alt, shift);
            if let Some(ev) = ev {
                win.dispatch_window_event(ev);
            }
            return LRESULT(0);
        }

        WM_CHAR => {
            if win.keyboard.borrow_mut().take_suppressed_char() {
                return LRESULT(0);
            }
            if win.is_main
                && (win.shared.text_input_focus_count.get() > 0
                    || win.shared.omnibox_isolated.get())
                && matches!(wparam.0, 0x01 | 0x03 | 0x16 | 0x18)
                && is_ctrl_only_down()
            {
                return LRESULT(0);
            }
            let is_repeat = (lparam.0 & 0x4000_0000) != 0;
            let ev = win
                .keyboard
                .borrow_mut()
                .on_char((wparam.0 & 0xFFFF) as u16, is_repeat);
            if let Some(ev) = ev {
                win.dispatch_window_event(ev);
            }
            return LRESULT(0);
        }

        WM_SYSCHAR_MSG => {
            if win.keyboard.borrow_mut().take_suppressed_char() {
                return LRESULT(0);
            }
        }

        WM_KEYUP | WM_SYSKEYUP => {
            let vk = wparam.0 as u32;
            if is_volume_vk(vk) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            if is_media_vk(vk) && !win.shared.keymap.borrow().has_custom_binding_for_vk(vk) {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let ev = win.keyboard.borrow_mut().on_key_up(vk, is_shift_down());
            if let Some(ev) = ev {
                win.dispatch_window_event(ev);
            }
            return LRESULT(0);
        }

        WM_DROPFILES => {
            let paths = extract_drop_files(wparam);
            if !paths.is_empty() {
                if win.is_main {
                    if let Some(h) = win.shared.handlers.borrow().as_ref() {
                        (h.on_drop)(paths);
                    }
                } else {
                    let cb = match &*win.role.borrow() {
                        WindowRole::Floating(cfg) => cfg.on_drop.clone(),
                        _ => None,
                    };
                    if let Some(cb) = cb {
                        cb(paths);
                    }
                }
            }
            return LRESULT(0);
        }

        _ => {}
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}
