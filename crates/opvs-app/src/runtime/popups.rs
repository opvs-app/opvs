use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use opvs_ui::{ChatToastWindow, ControlState, DebugWindow, MainWindow, Theme, UpdatesState};
use slint::{ComponentHandle, ModelRc, PhysicalPosition, PhysicalSize, Timer};

use crate::win_drop::{self, OwnedPopupLayout, PopupHAlign, WinRect};
use crate::{skins, AppState};

pub(crate) const DEBUG_WIN_TITLE: &str = "OPVS Debug";
pub(crate) const CHAT_TOAST_WIN_TITLE: &str = "OPVS ChatToast";

const TOP_BAR_LOGICAL_H: f32 = 56.0;
const TASK_BAR_LOGICAL_H: f32 = 34.0;
const DOCK_NORMAL_LOGICAL_H: f32 = 84.0;
const DRAWER_MIN_LOGICAL_W: f32 = 240.0;

macro_rules! sync_prop {
    ($win:expr, $get:ident, $set:ident, $val:expr) => {{
        let v = $val;
        if $win.$get() != v {
            $win.$set(v);
        }
    }};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PopupRect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Default)]
struct SinglePopupTrack {
    shown: bool,
    last_rect: Option<PopupRect>,
    last_layout: Option<OwnedPopupLayout>,
    last_topmost: bool,
    show_gen: Rc<Cell<u64>>,
}

impl SinglePopupTrack {
    fn bump_gen(&self) -> u64 {
        let next = self.show_gen.get().wrapping_add(1);
        self.show_gen.set(next);
        next
    }

    fn mark_hidden(&mut self) {
        self.shown = false;
        self.last_rect = None;
        self.last_layout = None;
        self.bump_gen();
    }
}

#[derive(Clone, Copy)]
enum PopupSlot {
    Debug,
    ChatToast,
}

#[derive(Default)]
pub(crate) struct PopupWindowsState {
    debug: SinglePopupTrack,
    chat_toast: SinglePopupTrack,
}

impl PopupWindowsState {
    fn slot(&self, slot: PopupSlot) -> &SinglePopupTrack {
        match slot {
            PopupSlot::Debug => &self.debug,
            PopupSlot::ChatToast => &self.chat_toast,
        }
    }

    fn slot_mut(&mut self, slot: PopupSlot) -> &mut SinglePopupTrack {
        match slot {
            PopupSlot::Debug => &mut self.debug,
            PopupSlot::ChatToast => &mut self.chat_toast,
        }
    }
}

fn safe_scale(v: f32) -> f32 {
    if v.is_finite() && v > 0.25 {
        v
    } else {
        1.0
    }
}

fn content_top_px(
    scale: f32,
    ui_scale: f32,
    is_mini: bool,
    is_fullscreen: bool,
    plugin_task_visible: bool,
    party_invite_visible: bool,
) -> i32 {
    let show_strip = !is_mini && (party_invite_visible || (!is_fullscreen && plugin_task_visible));
    let top_log = TOP_BAR_LOGICAL_H + if show_strip { TASK_BAR_LOGICAL_H } else { 0.0 };
    (top_log * ui_scale * scale).round() as i32
}

fn effective_dock_px(scale: f32, ui_scale: f32, web_fullscreen_canvas: bool) -> i32 {
    if web_fullscreen_canvas {
        0
    } else {
        (DOCK_NORMAL_LOGICAL_H * ui_scale * scale).round() as i32
    }
}

pub(crate) fn compute_debug_rect(
    main: WinRect,
    scale: f32,
    ui_scale: f32,
    top_px: i32,
    dock_px: i32,
) -> PopupRect {
    let s = safe_scale(scale);
    let us = safe_scale(ui_scale);
    let win_w_log = (main.width() as f32) / s;
    let win_h_log = (main.height() as f32) / s;
    let top_log = (top_px as f32) / s;
    let dock_log = (dock_px as f32) / s;

    let w_log = (1280.0 * us).min((win_w_log - 32.0).max(420.0));
    let h_log = (760.0 * us).min((win_h_log - top_log - dock_log - 20.0).max(260.0));

    let w_px = (w_log * s).round().max(420.0) as i32;
    let h_px = (h_log * s).round().max(240.0) as i32;
    let x = main.left + ((main.width() - w_px) / 2);
    let y = main.top + top_px + (8.0 * s).round() as i32;

    PopupRect {
        x,
        y,
        width: w_px,
        height: h_px,
    }
}

fn debug_popup_layout(scale: f32, ui_scale: f32, top_px: i32, dock_px: i32) -> OwnedPopupLayout {
    let s = safe_scale(scale);
    let us = safe_scale(ui_scale);
    OwnedPopupLayout {
        h_align: PopupHAlign::Center,
        top_margin_px: top_px + (8.0 * s).round() as i32,
        bottom_margin_px: dock_px + (12.0 * s).round() as i32,
        max_w_inset_px: (32.0 * s).round() as i32,
        min_w_px: (420.0 * s).round().max(420.0) as i32,
        min_h_px: (260.0 * s).round().max(240.0) as i32,
        target_w_px: (1280.0 * us * s).round() as i32,
        target_h_px: (760.0 * us * s).round() as i32,
    }
}

fn chat_toast_drawer_reserve_log(
    win_w_log: f32,
    ui_scale: f32,
    right_drawer_open: bool,
    right_drawer_custom_w: f32,
) -> f32 {
    if !right_drawer_open {
        return 0.0;
    }
    let us = safe_scale(ui_scale);
    let default_w = (win_w_log * 0.27).max(300.0 * us).min(540.0 * us);
    let max_w = (win_w_log - 140.0).max(DRAWER_MIN_LOGICAL_W);
    let dw = if right_drawer_custom_w.is_finite() && right_drawer_custom_w > 0.0 {
        right_drawer_custom_w
    } else {
        default_w
    }
    .clamp(DRAWER_MIN_LOGICAL_W, max_w);
    dw + 16.0
}

pub(crate) fn compute_chat_toast_rect(
    main: WinRect,
    scale: f32,
    ui_scale: f32,
    top_px: i32,
    right_drawer_open: bool,
    right_drawer_custom_w: f32,
) -> Option<PopupRect> {
    let s = safe_scale(scale);
    let us = safe_scale(ui_scale);
    let win_w_log = (main.width() as f32) / s;
    let drawer_reserve =
        chat_toast_drawer_reserve_log(win_w_log, us, right_drawer_open, right_drawer_custom_w);

    if win_w_log - drawer_reserve < 240.0 {
        return None;
    }

    let w_log = (360.0 * us).min((win_w_log - 28.0 - drawer_reserve).max(220.0));
    let w_px = (w_log * s).round().max(220.0) as i32;
    let h_px = (54.0 * s).round().max(48.0) as i32;
    let x = main.left + (14.0 * s).round() as i32;
    let y = main.top + top_px + (8.0 * s).round() as i32;

    Some(PopupRect {
        x,
        y,
        width: w_px,
        height: h_px,
    })
}

fn chat_toast_popup_layout(
    main: WinRect,
    scale: f32,
    ui_scale: f32,
    top_px: i32,
    right_drawer_open: bool,
    right_drawer_custom_w: f32,
) -> OwnedPopupLayout {
    let s = safe_scale(scale);
    let us = safe_scale(ui_scale);
    let win_w_log = (main.width() as f32) / s;
    let drawer_reserve =
        chat_toast_drawer_reserve_log(win_w_log, us, right_drawer_open, right_drawer_custom_w);
    let h_px = (54.0 * s).round().max(48.0) as i32;
    OwnedPopupLayout {
        h_align: PopupHAlign::Left {
            margin_px: (14.0 * s).round() as i32,
        },
        top_margin_px: top_px + (8.0 * s).round() as i32,
        bottom_margin_px: (8.0 * s).round() as i32,
        max_w_inset_px: ((28.0 + drawer_reserve) * s).round() as i32,
        min_w_px: (220.0 * s).round().max(220.0) as i32,
        min_h_px: h_px,
        target_w_px: (360.0 * us * s).round() as i32,
        target_h_px: h_px,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_popup_visibility<W: ComponentHandle>(
    st: &AppState,
    slot: PopupSlot,
    win: &W,
    title: &'static str,
    no_activate: bool,
    restore_main_focus: bool,
    want_visible: bool,
    rect: PopupRect,
    layout: OwnedPopupLayout,
    topmost: bool,
) {
    let (was_shown, last_rect, last_layout, last_topmost, show_gen) = {
        let state = st.popup_windows.borrow();
        let t = state.slot(slot);
        (
            t.shown,
            t.last_rect,
            t.last_layout,
            t.last_topmost,
            Rc::clone(&t.show_gen),
        )
    };

    if !want_visible {
        if was_shown {
            st.popup_windows.borrow_mut().slot_mut(slot).mark_hidden();
            let _ = win.hide();
            if win_drop::is_owned_popup_attached(title) {
                win_drop::hide_owned_popup(title);
            }
        }
        return;
    }

    let slint_win = win.window();
    if !was_shown {
        let expected_gen = st.popup_windows.borrow().slot(slot).bump_gen();
        slint_win.set_size(PhysicalSize::new(
            rect.width.max(1) as u32,
            rect.height.max(1) as u32,
        ));
        slint_win.set_position(PhysicalPosition::new(rect.x, rect.y));

        if win_drop::is_owned_popup_attached(title) {
            win_drop::set_popup_attaching(true);
            let _ = win.show();
            let _ = win_drop::show_owned_popup(
                title,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                topmost,
                layout,
            );
            win_drop::set_popup_attaching(false);
        } else {
            win_drop::set_popup_attaching(true);
            let _ = win.show();
            let attached = win_drop::attach_owned_popup(
                title,
                no_activate,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                topmost,
                restore_main_focus,
                layout,
            );
            win_drop::set_popup_attaching(false);
            if !attached {
                let gen_flag = Rc::clone(&show_gen);
                Timer::single_shot(Duration::from_millis(60), move || {
                    if gen_flag.get() != expected_gen || !win_drop::is_main_window_visible() {
                        return;
                    }
                    win_drop::set_popup_attaching(true);
                    let _ = win_drop::attach_owned_popup(
                        title,
                        no_activate,
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                        topmost,
                        restore_main_focus,
                        layout,
                    );
                    win_drop::set_popup_attaching(false);
                });
            }
        }
        if show_gen.get() == expected_gen {
            let mut state = st.popup_windows.borrow_mut();
            let track = state.slot_mut(slot);
            track.shown = true;
            track.last_rect = Some(rect);
            track.last_layout = Some(layout);
            track.last_topmost = topmost;
            drop(state);
            slint_win.request_redraw();
        }
    } else if last_rect != Some(rect) || last_layout != Some(layout) || last_topmost != topmost {
        if last_rect.map(|r| (r.width, r.height)) != Some((rect.width, rect.height)) {
            slint_win.set_size(PhysicalSize::new(
                rect.width.max(1) as u32,
                rect.height.max(1) as u32,
            ));
        }
        let _ = win_drop::sync_owned_popup_bounds(
            title,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            topmost,
            layout,
        );
        let mut state = st.popup_windows.borrow_mut();
        let track = state.slot_mut(slot);
        track.last_rect = Some(rect);
        track.last_layout = Some(layout);
        track.last_topmost = topmost;
    }
}

/// Открывает стеклянную панель Настроек в едином правом слоте `MainWindow` (`mode == 0`).
pub(crate) fn open_settings_window(ui: &MainWindow, section: i32) {
    ui.set_room_card_open(false);
    if ui.get_right_drawer_mode() == 2 && !ui.global::<ControlState>().get_is_detached() {
        ui.set_control_panel_open(false);
    }
    if section == 10 {
        ui.global::<UpdatesState>().set_active_subtab(0);
    }
    ui.set_settings_section(section);
    ui.set_right_drawer_mode(0);
    ui.set_right_drawer_open(true);
}

pub(crate) fn sync_popup_windows_theme(ui: &MainWindow, st: &AppState) {
    if let Some(w) = st.debug_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        skins::sync_theme_to_debug(ui, &w);
    }
    if let Some(w) = st
        .chat_toast_win
        .borrow()
        .as_ref()
        .and_then(|w| w.upgrade())
    {
        skins::sync_theme_to_chat_toast(ui, &w);
    }
}

pub(crate) fn bind_popup_windows(
    ui: &MainWindow,
    dbg: &DebugWindow,
    toast: &ChatToastWindow,
    st: &AppState,
) {
    *st.debug_win.borrow_mut() = Some(dbg.as_weak());
    *st.chat_toast_win.borrow_mut() = Some(toast.as_weak());

    sync_popup_windows_theme(ui, st);

    dbg.set_logs(ModelRc::from(st.debug_logs_model.clone()));

    // 1. DebugWindow callbacks
    {
        let ui_weak = ui.as_weak();
        dbg.on_copy_dump(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_copy_debug_dump();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        dbg.on_clear_cache(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_clear_cache();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        dbg.on_clear_logs(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_clear_debug_logs();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        dbg.on_close_panel(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_debug_open(false);
                win_drop::set_debug_open_flag(false);
            }
        });
    }

    // 2. ChatToastWindow callbacks
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        toast.on_open_chat(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            super::search::close_omnibox(&ui, &st);
            ui.set_signal_path_open(false);
            ui.set_cover_lightbox_open(false);
            ui.set_room_card_open(false);
            if ui.get_right_drawer_mode() == 2 && !ui.global::<ControlState>().get_is_detached() {
                ui.set_control_panel_open(false);
            }
            ui.set_right_drawer_mode(3);
            ui.set_right_drawer_open(true);
            ui.set_party_chat_toast_visible(false);
            ui.invoke_party_chat_opened();
            st.last_top_activity.set(Instant::now());
            ui.set_top_osd_visible(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        toast.on_dismiss(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_party_chat_toast_visible(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        toast.on_user_activity(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_top_bar_activity();
            }
        });
    }

    // Регистрируем оба owned popup до первого show(), чтобы ChatToastWindow сразу имел WS_EX_NOACTIVATE.
    let scale = safe_scale(ui.window().scale_factor());
    let ui_scale = safe_scale(ui.global::<Theme>().get_ui_scale());
    let init_top = content_top_px(scale, ui_scale, false, false, false, false);
    let init_dock = effective_dock_px(scale, ui_scale, false);
    let init_main = win_drop::main_window_rect().unwrap_or(WinRect {
        left: 0,
        top: 0,
        right: 1280,
        bottom: 720,
    });
    let dbg_layout = debug_popup_layout(scale, ui_scale, init_top, init_dock);
    let toast_layout = chat_toast_popup_layout(init_main, scale, ui_scale, init_top, false, 0.0);

    win_drop::set_popup_attaching(true);
    if win_drop::attach_owned_popup(
        DEBUG_WIN_TITLE,
        false,
        0,
        0,
        dbg_layout.min_w_px,
        dbg_layout.min_h_px,
        false,
        false,
        dbg_layout,
    ) {
        win_drop::hide_owned_popup(DEBUG_WIN_TITLE);
    }
    if win_drop::attach_owned_popup(
        CHAT_TOAST_WIN_TITLE,
        true,
        0,
        0,
        toast_layout.min_w_px,
        toast_layout.min_h_px,
        false,
        false,
        toast_layout,
    ) {
        win_drop::hide_owned_popup(CHAT_TOAST_WIN_TITLE);
    }
    win_drop::set_popup_attaching(false);
}

/// Вызывается из 35-мс таймера: синхронизирует видимость, данные и геометрию owned popup-окон.
pub(super) fn sync_popup_windows_ui(ui: &MainWindow, st: &AppState) {
    let main_win = ui.window();
    if main_win.is_minimized() || !win_drop::is_main_window_visible() {
        hide_all_popup_windows(st);
        return;
    }

    let main_rect = win_drop::main_window_rect().unwrap_or_else(|| {
        let pos = main_win.position();
        let sz = main_win.size();
        WinRect {
            left: pos.x,
            top: pos.y,
            right: pos.x + sz.width as i32,
            bottom: pos.y + sz.height as i32,
        }
    });
    if main_rect.width() < 120 || main_rect.height() < 120 {
        return;
    }

    let scale = safe_scale(main_win.scale_factor());
    let ui_scale = safe_scale(ui.global::<Theme>().get_ui_scale());
    let is_mini = ui.get_is_mini();
    let is_fs = ui.get_is_fullscreen();
    let topmost = ui.get_is_pinned() || is_fs;
    let top_px = content_top_px(
        scale,
        ui_scale,
        is_mini,
        is_fs,
        ui.get_plugin_task_visible(),
        ui.get_party_invite_visible(),
    );
    let web_fs_canvas = ui.get_web_active() && ui.get_active_nav() == 0;
    let dock_px = effective_dock_px(scale, ui_scale, web_fs_canvas);

    // 1. DebugWindow (F12, WS_EX_TOOLWINDOW, активируемое)
    let dbg_opt = st.debug_win.borrow().as_ref().and_then(|w| w.upgrade());
    if let Some(dbg) = dbg_opt {
        let want = ui.get_debug_open();
        if want {
            sync_prop!(
                dbg,
                get_window_info,
                set_window_info,
                ui.get_debug_window_info()
            );
            sync_prop!(
                dbg,
                get_player_info,
                set_player_info,
                ui.get_debug_player_info()
            );
            sync_prop!(
                dbg,
                get_modules_info,
                set_modules_info,
                ui.get_debug_modules_info()
            );
        }
        let rect = compute_debug_rect(main_rect, scale, ui_scale, top_px, dock_px);
        let layout = debug_popup_layout(scale, ui_scale, top_px, dock_px);
        apply_popup_visibility(
            st,
            PopupSlot::Debug,
            &dbg,
            DEBUG_WIN_TITLE,
            false,
            false,
            want,
            rect,
            layout,
            topmost,
        );
    }

    // 2. ChatToastWindow (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, никогда не крадёт фокус)
    let toast_opt = st
        .chat_toast_win
        .borrow()
        .as_ref()
        .and_then(|w| w.upgrade());
    if let Some(toast) = toast_opt {
        let chat_drawer_open = ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 3;
        let drawer_custom_w = match ui.get_right_drawer_mode() {
            0 => ui.get_settings_drawer_custom_w(),
            1 => ui.get_playlist_drawer_custom_w(),
            2 => ui.get_control_drawer_custom_w(),
            3 => ui.get_chat_drawer_custom_w(),
            _ => 0.0,
        };
        let rect_opt = compute_chat_toast_rect(
            main_rect,
            scale,
            ui_scale,
            top_px,
            ui.get_right_drawer_open(),
            drawer_custom_w,
        );
        let can_show_without_focus_steal = win_drop::is_owned_popup_attached(CHAT_TOAST_WIN_TITLE)
            || win_drop::is_main_window_foreground();
        let want = !is_mini
            && can_show_without_focus_steal
            && ui.get_party_in_room()
            && ui.get_party_chat_toast_visible()
            && !chat_drawer_open
            && !ui.get_room_card_open()
            && !ui.get_omnibox_open()
            && !ui.get_debug_open()
            && rect_opt.is_some();
        if want {
            sync_prop!(
                toast,
                get_sender,
                set_sender,
                ui.get_party_chat_toast_sender()
            );
            sync_prop!(toast, get_text, set_text, ui.get_party_chat_toast_text());
        }
        let rect = rect_opt.unwrap_or(PopupRect {
            x: main_rect.left + 14,
            y: main_rect.top + top_px + 8,
            width: 360,
            height: 54,
        });
        let layout = chat_toast_popup_layout(
            main_rect,
            scale,
            ui_scale,
            top_px,
            ui.get_right_drawer_open(),
            drawer_custom_w,
        );
        apply_popup_visibility(
            st,
            PopupSlot::ChatToast,
            &toast,
            CHAT_TOAST_WIN_TITLE,
            true,
            false,
            want,
            rect,
            layout,
            topmost,
        );
    }
}

pub(crate) fn handle_main_deactivated(ui: &MainWindow, st: &AppState, activated_own_popup: bool) {
    if !activated_own_popup && ui.get_omnibox_open() {
        super::search::close_omnibox(ui, st);
    }
}

pub(crate) fn handle_popup_close_requested(ui: &MainWindow, title: &str) {
    match title {
        DEBUG_WIN_TITLE => {
            ui.set_debug_open(false);
            win_drop::set_debug_open_flag(false);
        }
        CHAT_TOAST_WIN_TITLE => ui.set_party_chat_toast_visible(false),
        _ => {}
    }
}

pub(crate) fn hide_all_popup_windows(st: &AppState) {
    {
        let mut state = st.popup_windows.borrow_mut();
        state.debug.mark_hidden();
        state.chat_toast.mark_hidden();
    }
    let dbg_opt = st.debug_win.borrow().as_ref().and_then(|w| w.upgrade());
    let toast_opt = st
        .chat_toast_win
        .borrow()
        .as_ref()
        .and_then(|w| w.upgrade());
    if let Some(w) = dbg_opt {
        let _ = w.hide();
    }
    if let Some(w) = toast_opt {
        let _ = w.hide();
    }
    win_drop::hide_all_owned_popups();
}

/// Закрывает транзиентные оверлеи и прячет все owned popup-окна
/// при сворачивании главного окна или уходе в системный трей.
pub(crate) fn hide_popups_for_background(ui: &MainWindow, st: &AppState) {
    if ui.get_omnibox_open() {
        super::search::close_omnibox(ui, st);
    }
    if ui.get_room_card_open() {
        ui.set_room_card_open(false);
    }
    hide_all_popup_windows(st);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_rects_follow_main_window_and_dpi() {
        let main = WinRect {
            left: 200,
            top: 100,
            right: 1700,
            bottom: 975,
        }; // 1500x875 px @ 1.25x = 1200x700 logical

        let dbg = compute_debug_rect(main, 1.25, 1.0, 70, 0);
        assert_eq!(dbg.width, 1460); // (1200 - 32) * 1.25 = 1168 * 1.25
        assert_eq!(dbg.x, 200 + (1500 - 1460) / 2);

        let toast = compute_chat_toast_rect(main, 1.25, 1.0, 70, false, 0.0)
            .expect("toast должен помещаться");
        assert_eq!(toast.width, 450); // 360 * 1.25
        assert_eq!(toast.height, 68); // 54 * 1.25
    }

    #[test]
    fn popup_track_generation_invalidates_stale_show_timers() {
        let mut track = SinglePopupTrack::default();
        let gen1 = track.bump_gen();
        track.shown = true;
        assert_eq!(track.show_gen.get(), gen1);

        track.mark_hidden();
        assert!(!track.shown);
        assert_ne!(track.show_gen.get(), gen1);
    }
}
