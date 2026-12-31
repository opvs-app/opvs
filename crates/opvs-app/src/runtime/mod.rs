mod control_panel;
mod hotkeys;
mod net_handlers;
mod playback;
mod playlist;
mod plugins;
mod popups;
mod search;
mod timers;
mod ui_sync;
mod updates;

use opvs_ui::MainWindow;
use slint::ComponentHandle;

pub(crate) use control_panel::bind_control_and_context_menu;

use crate::AppState;

pub(crate) use hotkeys::{
    dispatch_hotkey_action, dispatch_media_command, handle_hotkey_captured, HotkeyRuntimeState,
    MediaCommandDedup,
};
pub(crate) use net_handlers::{
    broadcast_sync, flush_party_signals, flush_stream_signals, flush_voice_signals,
    is_guest_locked, share_current_watch, stop_p2p_stream,
};
pub(crate) use playback::pause_video_if_playing;
pub(crate) use playlist::{bind_playlist_window, handle_dropped_paths, sync_playlist_window_theme};
pub(crate) use popups::{
    bind_popup_windows, handle_main_deactivated, handle_popup_close_requested,
    hide_all_popup_windows, hide_popups_for_background, sync_popup_windows_theme,
    PopupWindowsState,
};
pub(crate) use search::{sync_omnibox_pill, OmniboxState};
pub(crate) use timers::start_timers;
pub(crate) use ui_sync::{
    build_module_items, persist_app_config_now, sync_all_ui, sync_turn_ui, ChatUnreadState,
    LibraryVirtualState,
};
pub(crate) use updates::{UpdaterEvent, UpdaterRuntimeState};

pub(crate) fn bind_ui_handlers(ui: &MainWindow, st: &AppState) {
    net_handlers::bind_debug_handlers(ui, st);
    net_handlers::bind_party_handlers(ui, st);
    net_handlers::bind_voice_handlers(ui, st);
    net_handlers::bind_p2p_handlers(ui, st);
    playback::bind_window_and_nav_handlers(ui, st);
    search::bind_omnibox_handlers(ui, st);
    playback::bind_playback_handlers(ui, st);
    playback::bind_library_handlers(ui, st);
    hotkeys::bind_hotkey_handlers(ui, st);
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_visible_range_changed(move |start, end| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let s = start.max(0) as usize;
            let e = (end.max(0) as usize).max(s);
            ui_sync::on_library_visible_range_changed(&ui, &st, s, e);
        });
    }
    net_handlers::bind_module_handler(ui, st);
    plugins::bind_plugin_handlers(ui, st);
    updates::bind_updates_handlers(ui, st);
}
