#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio_bridge;
mod autoeq_bridge;
mod debug_layer;
#[cfg(windows)]
mod platform_win;
mod providers;
mod runtime;
mod single_instance;
mod skins;
mod thumb_bridge;
mod web_bridge;
mod win_assoc;
mod win_drop;
mod win_system;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use mod_library::{LibraryModule, LibraryStore};
use mod_p2p_stream::{P2pStreamModule, RemoteAudioTrack, StreamMesh, StreamStore};
use mod_party::{PartyMesh, PartyModule, PartyStore, PartyTransport};
use mod_plugins::{PluginManager, PluginPillState, PluginTaskState, PluginWatchedState};
use mod_voice::{VoiceMesh, VoiceModule, VoiceStore};
#[cfg(windows)]
use mod_web::WebMouseKind;
use mod_web::{AdBlockUpdateOutcome, BlockerKind, WebModule, WebStore, WebViewHost};
use opvs_core::config::{UiLayoutSettings, UpdatesSettings, WebBookmark, WindowGeometry};
use opvs_core::{
    AppConfig, AppPaths, AudioHifiSettings, DesktopSettings, EventBus, IceServerConfig, Keymap,
    LogBuffer, MediaProviderRegistry, ModuleManager, SearchEvent, TurnMode, TurnSettings,
};
use opvs_player::{PlayerEngine, ScrubPreviewEngine};
use opvs_ui::{
    AccentItem, AutoEqCatalogItem, AutoEqItem, CatalogItem, ChapterItem, ChatToastWindow,
    ControlWindow, DebugLogItem, DebugWindow, FolderTreeItem, HotkeyItem, IndexedFolderItem,
    LibraryItem, MainWindow, ModuleItem, OmniboxResultItem, PartyChatItem, PartyPeerItem,
    PlaylistTrackItem, PlaylistWindow, PluginItem, PluginPillMenuRow, PluginSettingItem,
    PluginsState, SignalStageItem, SkinItem, TextEditBridge, Tr, TrackItem, VoiceDeviceItem,
    WebBookmarkItem,
};
use slint::{
    ComponentHandle, ModelRc, PhysicalPosition, PhysicalSize, Timer, TimerMode, VecModel, Weak,
};
use tracing::{error, info, warn};

pub(crate) const MEDIA_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "webm", "mov", "ts", "m4v", "flac", "mp3", "wav", "ogg", "opus", "m4a",
    "aac", "alac", "aiff", "aif", "ape", "wv", "mpc", "wma", "dsf", "dff", "cue",
];
pub(crate) const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "wav", "ogg", "opus", "m4a", "aac", "alac", "aiff", "aif", "ape", "wv", "mpc",
    "wma", "dsf", "dff", "cue",
];
pub(crate) const SUB_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "sup"];

pub(crate) struct SavedWindowState {
    pub(crate) size: PhysicalSize,
    pub(crate) pos: PhysicalPosition,
    pub(crate) was_pinned: bool,
}

pub(crate) struct TurnResolveResult {
    pub(crate) settings: TurnSettings,
    pub(crate) result: Result<(Vec<IceServerConfig>, String)>,
    pub(crate) silent: bool,
}

pub(crate) enum WebTaskResult {
    BlockerSelected {
        blocker: BlockerKind,
        result: Result<Option<String>, String>,
    },
    ListsUpdated {
        result: Result<AdBlockUpdateOutcome, String>,
        silent: bool,
    },
}

/// Состояние удержания кнопок «Пред.» / «След.» для плавной перемотки.
#[derive(Default)]
pub(crate) struct StepHoldState {
    pub(crate) dir: i32, // -1 = назад, 1 = вперёд, 0 = не зажато
    pub(crate) pressed_at: Option<Instant>,
    pub(crate) last_seek_at: Option<Instant>,
    pub(crate) did_seek: bool,
}

#[derive(Default)]
pub(crate) struct GuestStreamSession {
    pub(crate) title: String,
    pub(crate) codec_label: String,
    pub(crate) duration: f64,
    pub(crate) base_start_sec: f64,
    pub(crate) mpv_pos_origin: Option<f64>,
    pub(crate) video_url: String,
    pub(crate) audio_url: Option<String>,
    pub(crate) multi_audio: bool,
    pub(crate) tracks: Vec<RemoteAudioTrack>,
    pub(crate) selected_track_id: i64,
    pub(crate) reload_gen: u64,
}

impl GuestStreamSession {
    pub(crate) fn effective_timeline(&mut self, mpv_pos: f64, mpv_dur: f64) -> (f64, f64) {
        let dur = if self.duration > 0.0 {
            self.duration
        } else {
            mpv_dur.max(0.0)
        };
        let elapsed = if mpv_pos <= 0.0 {
            self.mpv_pos_origin = None;
            0.0
        } else {
            let origin = match self.mpv_pos_origin {
                Some(orig) if mpv_pos + 0.05 < orig => {
                    self.mpv_pos_origin = Some(mpv_pos);
                    mpv_pos
                }
                Some(orig) => orig,
                None => {
                    self.mpv_pos_origin = Some(mpv_pos);
                    mpv_pos
                }
            };
            (mpv_pos - origin).max(0.0)
        };
        let mut pos = (self.base_start_sec + elapsed).max(0.0);
        if dur > 0.0 {
            pos = pos.min(dur);
        }
        (pos, dur)
    }
}

/// Общий контейнер состояния приложения на главном потоке UI.
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) paths: AppPaths,
    pub(crate) force_portable_arg: bool,
    pub(crate) desktop_settings: Rc<RefCell<DesktopSettings>>,
    pub(crate) updates_settings: Rc<RefCell<UpdatesSettings>>,
    pub(crate) updater_state: Rc<RefCell<runtime::UpdaterRuntimeState>>,
    pub(crate) updater_tx: Sender<runtime::UpdaterEvent>,
    pub(crate) pending_prepared_update: Rc<RefCell<Option<mod_updater::PreparedUpdate>>>,
    pub(crate) pending_maximize_on_restore: Rc<Cell<bool>>,
    pub(crate) player: Arc<Mutex<PlayerEngine>>,
    pub(crate) manager: Arc<Mutex<ModuleManager>>,
    pub(crate) plugin_manager: PluginManager,
    pub(crate) providers: MediaProviderRegistry,
    pub(crate) omnibox_state: Rc<RefCell<runtime::OmniboxState>>,
    pub(crate) bus: EventBus,
    pub(crate) log_buffer: LogBuffer,
    pub(crate) library_store: LibraryStore,
    pub(crate) party_store: PartyStore,
    pub(crate) party_transport: PartyTransport,
    pub(crate) party_mesh: PartyMesh,
    pub(crate) voice_store: VoiceStore,
    pub(crate) voice_mesh: VoiceMesh,
    pub(crate) stream_store: StreamStore,
    pub(crate) stream_mesh: StreamMesh,
    pub(crate) web_store: WebStore,
    pub(crate) web_host: Rc<WebViewHost>,
    pub(crate) web_suppress_until: Rc<Cell<Instant>>,
    pub(crate) web_pending_sync: Rc<RefCell<Option<web_bridge::PendingWebSync>>>,
    pub(crate) omnibox_model: Rc<VecModel<OmniboxResultItem>>,
    pub(crate) modules_model: Rc<VecModel<ModuleItem>>,
    pub(crate) plugins_model: Rc<VecModel<PluginItem>>,
    pub(crate) plugin_settings_model: Rc<VecModel<PluginSettingItem>>,
    pub(crate) pill_menu_model: Rc<VecModel<PluginPillMenuRow>>,
    pub(crate) catalog_model: Rc<VecModel<CatalogItem>>,
    pub(crate) skins_list: Rc<RefCell<Vec<skins::SkinSpec>>>,
    pub(crate) skins_model: Rc<VecModel<SkinItem>>,
    pub(crate) accents_model: Rc<VecModel<AccentItem>>,
    pub(crate) enabled_plugins: Rc<RefCell<Vec<String>>>,
    pub(crate) active_plugin_task: Rc<RefCell<Option<PluginTaskState>>>,
    pub(crate) plugin_task_expires_at: Rc<Cell<Option<Instant>>>,
    pub(crate) active_plugin_pill: Rc<RefCell<Option<PluginPillState>>>,
    pub(crate) active_plugin_watched: Rc<RefCell<Option<PluginWatchedState>>>,
    pub(crate) last_plugin_playlist_uris: Rc<RefCell<Vec<String>>>,
    pub(crate) indexed_folders_model: Rc<VecModel<IndexedFolderItem>>,
    pub(crate) audio_model: Rc<VecModel<TrackItem>>,
    pub(crate) sub_model: Rc<VecModel<TrackItem>>,
    pub(crate) chapters_model: Rc<VecModel<ChapterItem>>,
    pub(crate) library_model: Rc<VecModel<LibraryItem>>,
    pub(crate) library_virtual: Rc<RefCell<runtime::LibraryVirtualState>>,
    pub(crate) library_video_folders_model: Rc<VecModel<FolderTreeItem>>,
    pub(crate) library_audio_folders_model: Rc<VecModel<FolderTreeItem>>,
    pub(crate) video_expanded_folders: Rc<RefCell<HashSet<String>>>,
    pub(crate) audio_expanded_folders: Rc<RefCell<HashSet<String>>>,
    pub(crate) queue_model: Rc<VecModel<LibraryItem>>,
    pub(crate) history_model: Rc<VecModel<LibraryItem>>,
    pub(crate) party_peers_model: Rc<VecModel<PartyPeerItem>>,
    pub(crate) party_chat_model: Rc<VecModel<PartyChatItem>>,
    pub(crate) party_chat_unread: Rc<RefCell<runtime::ChatUnreadState>>,
    pub(crate) voice_inputs_model: Rc<VecModel<VoiceDeviceItem>>,
    pub(crate) voice_outputs_model: Rc<VecModel<VoiceDeviceItem>>,
    pub(crate) debug_logs_model: Rc<VecModel<DebugLogItem>>,
    pub(crate) playlist_model: Rc<VecModel<PlaylistTrackItem>>,
    pub(crate) playlist_title: Rc<RefCell<String>>,
    pub(crate) playlist_win: Rc<RefCell<Option<Weak<PlaylistWindow>>>>,
    pub(crate) control_win: Rc<RefCell<Option<Weak<ControlWindow>>>>,
    pub(crate) debug_win: Rc<RefCell<Option<Weak<DebugWindow>>>>,
    pub(crate) chat_toast_win: Rc<RefCell<Option<Weak<ChatToastWindow>>>>,
    pub(crate) popup_windows: Rc<RefCell<runtime::PopupWindowsState>>,
    pub(crate) web_bookmarks: Rc<RefCell<Vec<WebBookmark>>>,
    pub(crate) web_bookmarks_model: Rc<VecModel<WebBookmarkItem>>,
    pub(crate) signal_stages_model: Rc<VecModel<SignalStageItem>>,
    pub(crate) autoeq_model: Rc<VecModel<AutoEqItem>>,
    pub(crate) autoeq_catalog_model: Rc<VecModel<AutoEqCatalogItem>>,
    pub(crate) autoeq_catalog: Rc<RefCell<autoeq_bridge::AutoEqCatalogState>>,
    pub(crate) autoeq_tx: Sender<autoeq_bridge::AutoEqCatalogEvent>,
    pub(crate) turn_tx: Sender<TurnResolveResult>,
    pub(crate) web_tx: Sender<WebTaskResult>,
    pub(crate) search_tx: Sender<SearchEvent>,
    pub(crate) audio_asset_tx: Sender<audio_bridge::AudioAssetResult>,
    pub(crate) audio_assets: Rc<RefCell<audio_bridge::AudioAssetLoader>>,
    pub(crate) thumbs: Rc<RefCell<thumb_bridge::ThumbManager>>,
    pub(crate) scrub_preview: Rc<RefCell<ScrubPreviewEngine>>,
    pub(crate) current_audio_bit_depth: Rc<Cell<Option<u8>>>,
    pub(crate) config_language: Rc<RefCell<String>>,
    pub(crate) config_theme: Rc<RefCell<String>>,
    pub(crate) config_accent: Rc<RefCell<String>>,
    pub(crate) config_skin_texture: Rc<RefCell<String>>,
    pub(crate) turn_settings: Rc<RefCell<TurnSettings>>,
    pub(crate) last_custom_turn_mode: Rc<RefCell<String>>,
    pub(crate) own_ice_servers: Rc<RefCell<Vec<IceServerConfig>>>,
    pub(crate) active_ice_servers: Rc<RefCell<Vec<IceServerConfig>>>,
    pub(crate) current_path: Rc<RefCell<String>>,
    pub(crate) last_direct_stream_url: Rc<RefCell<Option<String>>>,
    pub(crate) last_top_activity: Rc<Cell<Instant>>,
    pub(crate) last_dock_activity: Rc<Cell<Instant>>,
    pub(crate) saved_win_state: Rc<RefCell<Option<SavedWindowState>>>,
    pub(crate) window_geometry: Rc<RefCell<WindowGeometry>>,
    pub(crate) ui_layout: Rc<RefCell<UiLayoutSettings>>,
    pub(crate) audio_hifi: Rc<RefCell<AudioHifiSettings>>,
    pub(crate) keymap: Rc<RefCell<Keymap>>,
    pub(crate) hotkeys_model: Rc<VecModel<HotkeyItem>>,
    pub(crate) hotkey_runtime: Rc<RefCell<runtime::HotkeyRuntimeState>>,
    pub(crate) effective_audio_device: Rc<RefCell<String>>,
    pub(crate) active_cue: Rc<RefCell<Option<audio_bridge::ActiveCueState>>>,
    pub(crate) click_seq: Rc<Cell<u64>>,
    pub(crate) user_volume: Rc<Cell<f32>>,
    pub(crate) volume_max: Rc<Cell<f32>>,
    pub(crate) step_hold: Rc<RefCell<StepHoldState>>,
    pub(crate) ducking_mult: Rc<Cell<f32>>,
    pub(crate) guest_stream_session: Rc<RefCell<GuestStreamSession>>,
}

pub(crate) fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| exts.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed)))
        .unwrap_or(false)
}

thread_local! {
    static DEFERRED_UI_TASKS: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// Планирует выполнение `!Send` UI-задачи на следующей итерации event loop
/// (вне текущего `WndProc`/Slint-коллбэка и `Timer` — безопасно для `TrackPopupMenuEx` / `FileDialog`).
pub(crate) fn defer_ui(f: impl FnOnce() + 'static) {
    DEFERRED_UI_TASKS.with(|q| q.borrow_mut().push(Box::new(f)));
    let _ = slint::invoke_from_event_loop(|| {
        let tasks: Vec<_> = DEFERRED_UI_TASKS.with(|q| std::mem::take(&mut *q.borrow_mut()));
        for task in tasks {
            task();
        }
    });
}

pub(crate) fn format_time(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub(crate) fn format_tray_tooltip(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed == "OPVS" {
        "OPVS".to_string()
    } else {
        format!("OPVS — {trimmed}")
    }
}

pub(crate) fn hide_main_to_tray(ui: &MainWindow, st: &AppState) {
    if st.desktop_settings.borrow().pause_on_minimize {
        runtime::pause_video_if_playing(ui, st);
    }
    let hwnd = win_drop::main_hwnd();
    if hwnd == 0 {
        return;
    }
    let tip = format_tray_tooltip(ui.get_media_title().as_str());
    if !win_system::install_tray_icon(hwnd, &tip) {
        win_system::update_tray_tooltip(hwnd, &tip);
    }
    runtime::hide_popups_for_background(ui, st);
    win_drop::hide_floating_windows_for_tray(&["OPVS Playlist"]);
    let _ = ui.hide();
    win_system::hide_window_to_tray(hwnd);
}

pub(crate) fn restore_main_from_tray(ui: &MainWindow, st: &AppState) {
    let hwnd = win_drop::main_hwnd();
    win_system::remove_tray_icon(hwnd);
    let _ = ui.show();
    win_system::restore_window_from_tray(hwnd);
    win_drop::restore_floating_windows_from_tray();
    ui.window().set_minimized(false);
    if st.pending_maximize_on_restore.replace(false) && !ui.get_is_fullscreen() && !ui.get_is_mini()
    {
        ui.window().set_maximized(true);
        ui.set_is_maximized(true);
    }
    win_drop::ensure_main_window_frame();
    ui.window().request_redraw();
}

pub(crate) fn quit_app(ui: &MainWindow) {
    win_drop::set_minimize_to_tray_flag(false);
    win_system::remove_tray_icon(win_drop::main_hwnd());
    let _ = ui.hide();
    let _ = slint::quit_event_loop();
}

fn handle_launch_targets(ui: &MainWindow, st: &AppState, paths: &[PathBuf], urls: &[String]) {
    if !paths.is_empty() {
        runtime::handle_dropped_paths(paths, ui, st);
    } else if let Some(url) = urls.first() {
        match web_bridge::classify_url(url) {
            Some(web_bridge::UrlRoute::WebSite(clean)) => {
                web_bridge::open_web_url(ui, st, &clean, false);
            }
            Some(web_bridge::UrlRoute::DirectMedia(clean)) => {
                ui.invoke_search_submitted(clean.into());
            }
            None => {
                ui.invoke_search_submitted(url.clone().into());
            }
        }
    }
}

fn load_app_config(config_path: &Path) -> AppConfig {
    let Ok(raw) = fs::read_to_string(config_path) else {
        return AppConfig::default();
    };
    match serde_json::from_str::<AppConfig>(&raw) {
        Ok(mut cfg) => {
            let vmax = cfg.normalized_volume_max();
            cfg.volume_max = vmax;
            cfg.volume = if cfg.volume.is_finite() {
                cfg.volume.clamp(0.0, vmax)
            } else {
                80.0_f32.min(vmax)
            };
            cfg.ui_layout.sanitize();
            cfg.updates.sanitize();
            if cfg.migrate() {
                info!(
                    path = %config_path.display(),
                    version = cfg.config_version,
                    "Config migrated"
                );
                save_app_config(config_path, &cfg);
            }
            info!(
                path = %config_path.display(),
                volume = cfg.volume,
                volume_max = cfg.volume_max,
                "Loaded config"
            );
            cfg
        }
        Err(err) => {
            let bak_path = config_path.with_extension("json.bak");
            let _ = fs::copy(config_path, &bak_path);
            warn!(
                path = %config_path.display(),
                backup = %bak_path.display(),
                error = %err,
                "Corrupted config JSON backed up; using defaults"
            );
            AppConfig::default()
        }
    }
}

pub(crate) fn save_app_config(config_path: &Path, cfg: &AppConfig) {
    if let Some(parent) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let tmp = config_path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_ok() {
            if fs::rename(&tmp, config_path).is_err() {
                let _ = fs::remove_file(&tmp);
                if let Err(err) = fs::write(config_path, json) {
                    warn!("Failed to save {}: {err}", config_path.display());
                }
            }
        } else if let Err(err) = fs::write(config_path, json) {
            warn!("Failed to save {}: {err}", config_path.display());
        }
    }
}

pub(crate) fn sync_skins_and_accents_ui(st: &AppState) {
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let list = st.skins_list.borrow();
    let active_skin = st.config_theme.borrow();
    let active_accent = st.config_accent.borrow();
    st.skins_model
        .set_vec(skins::build_skin_items(&list, &active_skin, is_en));
    st.accents_model
        .set_vec(skins::build_accent_items(&active_accent, is_en));
}

fn sync_accent_picker_ui(ui: &MainWindow, st: &AppState) {
    let (h, s, v, hex) = skins::current_accent_hsv_hex(ui);
    let (hr, hg, hb) = skins::hsv_to_rgb(h, 1.0, 1.0);
    ui.set_accent_hue(h);
    ui.set_accent_sat(s);
    ui.set_accent_val(v);
    ui.set_accent_hue_color(slint::Color::from_rgb_u8(hr, hg, hb));
    ui.set_accent_hex(hex.into());
    ui.set_accent_is_custom(st.config_accent.borrow().starts_with('#'));
}

pub(crate) fn sync_secondary_windows_theme(ui: &MainWindow, st: &AppState) {
    sync_accent_picker_ui(ui, st);
    if let Some(pl) = st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        runtime::sync_playlist_window_theme(ui, &pl);
    }
    if let Some(ctrl) = st.control_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        skins::sync_theme_to_control(ui, &ctrl);
    }
    runtime::sync_popup_windows_theme(ui, st);
    if ui.get_has_waveform() {
        let theme = ui.global::<opvs_ui::Theme>();
        let acc = theme.get_accent();
        if let Some((bg_img, fg_img)) = st
            .audio_assets
            .borrow()
            .rerender_active_waveform([acc.red(), acc.green(), acc.blue()], theme.get_is_light())
        {
            ui.set_waveform_bg(bg_img);
            ui.set_waveform_fg(fg_img);
        }
    }
}

/// Синхронизирует `DesktopSettings` с реальным ключом `HKCU\...\Run\OPVS`
/// (подхватывает галочку Inno Setup и обновляет путь после переноса Portable-папки, не трогая реестр в `dev`).
fn sync_autostart_from_registry(st: &AppState) {
    match win_system::read_windows_autostart() {
        Some(entry) => {
            {
                let mut ds = st.desktop_settings.borrow_mut();
                ds.start_with_windows = true;
                ds.start_minimized = entry.start_minimized;
            }
            if st.paths.mode.as_str() != "dev" {
                if let Ok(exe) = std::env::current_exe() {
                    let expected = win_system::build_autostart_command(
                        &exe,
                        entry.start_minimized,
                        st.force_portable_arg,
                    );
                    if !entry.command.eq_ignore_ascii_case(&expected) {
                        if let Err(err) = win_system::sync_windows_autostart(
                            true,
                            entry.start_minimized,
                            st.force_portable_arg,
                        ) {
                            warn!("Failed to refresh moved autostart path: {err}");
                        }
                    }
                }
            }
        }
        None => {
            let mut ds = st.desktop_settings.borrow_mut();
            if ds.start_with_windows {
                ds.start_with_windows = false;
            }
        }
    }
}

fn sync_desktop_ui(ui: &MainWindow, st: &AppState) {
    let ds = st.desktop_settings.borrow();
    ui.set_desktop_minimize_to_tray(ds.minimize_to_tray);
    ui.set_desktop_start_with_windows(ds.start_with_windows);
    ui.set_desktop_start_minimized(ds.start_minimized);
    ui.set_desktop_pause_on_minimize(ds.pause_on_minimize);
    ui.set_desktop_assoc_registered(win_assoc::is_registered());
    ui.set_storage_mode_badge(st.paths.mode.as_str().to_ascii_uppercase().into());
    win_drop::set_minimize_to_tray_flag(ds.minimize_to_tray);
}

fn bind_desktop_handlers(ui: &MainWindow, st: &AppState) {
    sync_autostart_from_registry(st);
    sync_desktop_ui(ui, st);

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_toggle_minimize_to_tray(move || {
            let next = {
                let mut ds = st.desktop_settings.borrow_mut();
                ds.minimize_to_tray = !ds.minimize_to_tray;
                ds.minimize_to_tray
            };
            if !next {
                win_system::remove_tray_icon(win_drop::main_hwnd());
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_desktop_ui(&ui, &st);
                let en = st.config_language.borrow().eq_ignore_ascii_case("en");
                let msg = match (en, next) {
                    (true, true) => "Close button hides OPVS to tray",
                    (true, false) => "Close button exits OPVS",
                    (false, true) => "Закрытие сворачивает OPVS в трей",
                    (false, false) => "Закрытие завершает OPVS",
                };
                ui.set_status_text(msg.into());
            }
            runtime::persist_app_config_now(&st);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_toggle_start_with_windows(move || {
            let (next, start_min) = {
                let ds = st.desktop_settings.borrow();
                (!ds.start_with_windows, ds.start_minimized)
            };
            let en = st.config_language.borrow().eq_ignore_ascii_case("en");
            match win_system::sync_windows_autostart(next, start_min, st.force_portable_arg) {
                Ok(()) => {
                    st.desktop_settings.borrow_mut().start_with_windows = next;
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_desktop_ui(&ui, &st);
                        let msg = match (en, next) {
                            (true, true) => "Windows autostart enabled",
                            (true, false) => "Windows autostart disabled",
                            (false, true) => "Автозапуск с Windows включён",
                            (false, false) => "Автозапуск с Windows выключен",
                        };
                        ui.set_status_text(msg.into());
                    }
                    runtime::persist_app_config_now(&st);
                }
                Err(err) => {
                    warn!("Failed to update Windows autostart: {err}");
                    if let Some(ui) = ui_weak.upgrade() {
                        let msg = if en {
                            format!("Autostart error: {err}")
                        } else {
                            format!("Ошибка автозапуска: {err}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_toggle_start_minimized(move || {
            let (autostart_on, next_min) = {
                let mut ds = st.desktop_settings.borrow_mut();
                ds.start_minimized = !ds.start_minimized;
                (ds.start_with_windows, ds.start_minimized)
            };
            if autostart_on {
                if let Err(err) =
                    win_system::sync_windows_autostart(true, next_min, st.force_portable_arg)
                {
                    warn!("Failed to refresh Windows autostart args: {err}");
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_desktop_ui(&ui, &st);
                let en = st.config_language.borrow().eq_ignore_ascii_case("en");
                let msg = match (en, next_min) {
                    (true, true) => "Autostart: start minimized to tray",
                    (true, false) => "Autostart: open window normally",
                    (false, true) => "Автозапуск: старт свёрнутым в трей",
                    (false, false) => "Автозапуск: обычное открытие окна",
                };
                ui.set_status_text(msg.into());
            }
            runtime::persist_app_config_now(&st);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_toggle_pause_on_minimize(move || {
            let next = {
                let mut ds = st.desktop_settings.borrow_mut();
                ds.pause_on_minimize = !ds.pause_on_minimize;
                ds.pause_on_minimize
            };
            if let Some(ui) = ui_weak.upgrade() {
                sync_desktop_ui(&ui, &st);
                let en = st.config_language.borrow().eq_ignore_ascii_case("en");
                let msg = match (en, next) {
                    (true, true) => "Pause video on minimize: On",
                    (true, false) => "Pause video on minimize: Off",
                    (false, true) => "Пауза видео при сворачивании: Вкл",
                    (false, false) => "Пауза видео при сворачивании: Выкл",
                };
                ui.set_status_text(msg.into());
            }
            runtime::persist_app_config_now(&st);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_register_assocs(move || {
            let en = st.config_language.borrow().eq_ignore_ascii_case("en");
            match win_assoc::register_file_associations(&st.paths, st.force_portable_arg) {
                Ok(summary) => {
                    let _ = win_assoc::open_default_apps_settings();
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_desktop_ui(&ui, &st);
                        let msg = if en {
                            format!(
                                "Registered {} formats ({} Icon Pack icons)",
                                summary.registered_count, summary.custom_icons_count
                            )
                        } else {
                            format!(
                                "Зарегистрировано {} форматов ({} иконок Icon Pack)",
                                summary.registered_count, summary.custom_icons_count
                            )
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => {
                    warn!("Failed to register file associations: {err}");
                    if let Some(ui) = ui_weak.upgrade() {
                        let msg = if en {
                            format!("Association error: {err}")
                        } else {
                            format!("Ошибка ассоциаций: {err}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_unregister_assocs(move || {
            let en = st.config_language.borrow().eq_ignore_ascii_case("en");
            match win_assoc::unregister_file_associations() {
                Ok(()) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_desktop_ui(&ui, &st);
                        ui.set_status_text(
                            if en {
                                "File associations removed"
                            } else {
                                "Файловые ассоциации удалены"
                            }
                            .into(),
                        );
                    }
                }
                Err(err) => {
                    warn!("Failed to unregister file associations: {err}");
                    if let Some(ui) = ui_weak.upgrade() {
                        let msg = if en {
                            format!("Association error: {err}")
                        } else {
                            format!("Ошибка ассоциаций: {err}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_desktop_open_default_apps(move || {
            if !win_assoc::open_default_apps_settings() {
                if let Some(ui) = ui_weak.upgrade() {
                    let en = st.config_language.borrow().eq_ignore_ascii_case("en");
                    ui.set_status_text(
                        if en {
                            "Could not open Windows Default Apps settings"
                        } else {
                            "Не удалось открыть «Приложения по умолчанию» Windows"
                        }
                        .into(),
                    );
                }
            }
        });
    }
}

fn bind_layout_handlers(ui: &MainWindow, st: &AppState) {
    {
        let layout = st.ui_layout.borrow();
        ui.set_library_sidebar_custom_w(layout.library_sidebar_w.unwrap_or(0.0));
        ui.set_settings_drawer_custom_w(layout.settings_drawer_w.unwrap_or(0.0));
        ui.set_playlist_drawer_custom_w(layout.playlist_drawer_w.unwrap_or(0.0));
        ui.set_control_drawer_custom_w(layout.control_drawer_w.unwrap_or(0.0));
        ui.set_chat_drawer_custom_w(layout.chat_drawer_w.unwrap_or(0.0));
    }

    {
        let st = st.clone();
        ui.on_library_sidebar_width_changed(move |w| {
            let next = if w.is_finite() && w > 0.0 {
                Some(w)
            } else {
                None
            };
            st.ui_layout.borrow_mut().set_library_sidebar_w(next);
            runtime::persist_app_config_now(&st);
        });
    }

    {
        let st = st.clone();
        ui.on_right_drawer_width_changed(move |mode, w| {
            let next = if w.is_finite() && w > 0.0 {
                Some(w)
            } else {
                None
            };
            st.ui_layout.borrow_mut().set_drawer_width(mode, next);
            runtime::persist_app_config_now(&st);
        });
    }
}

fn bind_skin_handlers(ui: &MainWindow, st: &AppState) {
    // Восстанавливаем сохранённый скин, акцент и кастомную текстуру при старте
    {
        let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
        let list = st.skins_list.borrow();
        let wanted = st.config_theme.borrow().clone();
        if let Some(spec) = skins::resolve_skin_id(&list, &wanted) {
            skins::apply_skin(ui, spec);
            *st.config_theme.borrow_mut() = spec.id.clone();
        }
        let saved_accent = st.config_accent.borrow().clone();
        if !saved_accent.is_empty() && skins::apply_accent(ui, &saved_accent, is_en).is_none() {
            st.config_accent.borrow_mut().clear();
        }
        let saved_tex = st.config_skin_texture.borrow().clone();
        if !saved_tex.is_empty() && !skins::apply_texture_file(ui, Path::new(&saved_tex)) {
            st.config_skin_texture.borrow_mut().clear();
        }
    }

    sync_skins_and_accents_ui(st);
    sync_accent_picker_ui(ui, st);

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_toggle_light_mode(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let target_id = if st.config_theme.borrow().as_str() == "builtin:studio-light" {
                skins::DEFAULT_SKIN_ID
            } else {
                "builtin:studio-light"
            };
            let saved_accent = st.config_accent.borrow().clone();
            let applied_name = {
                let list = st.skins_list.borrow();
                list.iter().find(|s| s.id == target_id).map(|spec| {
                    skins::apply_skin(&ui, spec);
                    *st.config_theme.borrow_mut() = spec.id.clone();
                    if !saved_accent.is_empty() {
                        let _ = skins::apply_accent(&ui, &saved_accent, is_en);
                    }
                    st.config_skin_texture.borrow_mut().clear();
                    spec.manifest.name.clone()
                })
            };
            if let Some(name) = applied_name {
                sync_secondary_windows_theme(&ui, &st);
                sync_skins_and_accents_ui(&st);
                runtime::persist_app_config_now(&st);
                let msg = if is_en {
                    format!("Theme: {name}")
                } else {
                    format!("Тема: {name}")
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_select_skin(move |id| {
            let id_str = id.as_str();
            let Some(ui) = ui_weak.upgrade() else { return };
            let applied_name = {
                let list = st.skins_list.borrow();
                list.iter().find(|s| s.id == id_str).map(|spec| {
                    skins::apply_skin(&ui, spec);
                    *st.config_theme.borrow_mut() = spec.id.clone();
                    st.config_accent.borrow_mut().clear();
                    st.config_skin_texture.borrow_mut().clear();
                    spec.manifest.name.clone()
                })
            };
            if let Some(name) = applied_name {
                let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
                sync_secondary_windows_theme(&ui, &st);
                sync_skins_and_accents_ui(&st);
                runtime::persist_app_config_now(&st);
                let msg = if is_en {
                    format!("Skin: {name}")
                } else {
                    format!("Скин: {name}")
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_select_accent(move |id| {
            let id_str = id.as_str();
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            if let Some(name) = skins::apply_accent(&ui, id_str, is_en) {
                *st.config_accent.borrow_mut() = id_str.to_string();
                sync_secondary_windows_theme(&ui, &st);
                sync_skins_and_accents_ui(&st);
                runtime::persist_app_config_now(&st);
                let msg = if is_en {
                    format!("Accent: {name}")
                } else {
                    format!("Акцент: {name}")
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_preview_custom_accent(move |h, s, v| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (hr, hg, hb) = skins::hsv_to_rgb(h, 1.0, 1.0);
            ui.set_accent_hue_color(slint::Color::from_rgb_u8(hr, hg, hb));
            let (r, g, b) = skins::hsv_to_rgb(h, s, v);
            let hex = skins::apply_custom_accent_rgb(&ui, r, g, b);
            ui.set_accent_hex(hex.into());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_commit_custom_accent(move |h, s, v| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let (r, g, b) = skins::hsv_to_rgb(h, s, v);
            let hex = skins::apply_custom_accent_rgb(&ui, r, g, b);
            *st.config_accent.borrow_mut() = hex.clone();
            sync_secondary_windows_theme(&ui, &st);
            sync_skins_and_accents_ui(&st);
            runtime::persist_app_config_now(&st);
            let msg = if is_en {
                format!("Accent: {hex}")
            } else {
                format!("Акцент: {hex}")
            };
            ui.set_status_text(msg.into());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_apply_accent_hex(move |raw| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            if let Some((hex, r, g, b)) = skins::normalize_custom_accent_hex(raw.as_str()) {
                skins::apply_custom_accent_rgb(&ui, r, g, b);
                *st.config_accent.borrow_mut() = hex.clone();
                sync_secondary_windows_theme(&ui, &st);
                sync_skins_and_accents_ui(&st);
                runtime::persist_app_config_now(&st);
                let msg = if is_en {
                    format!("Accent: {hex}")
                } else {
                    format!("Акцент: {hex}")
                };
                ui.set_status_text(msg.into());
            } else {
                ui.set_status_text(
                    if is_en {
                        "Invalid HEX color (use #RRGGBB)"
                    } else {
                        "Неверный HEX-цвет (формат #RRGGBB)"
                    }
                    .into(),
                );
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_pick_skin_texture(move || {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            defer_ui(move || {
                let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
                let filter_label = if is_en {
                    "Skin textures"
                } else {
                    "Текстуры скина"
                };
                let picked = rfd::FileDialog::new()
                    .add_filter(filter_label, &["png", "jpg", "jpeg", "webp", "bmp"])
                    .pick_file();
                if let (Some(path), Some(ui)) = (picked, ui_weak.upgrade()) {
                    if skins::apply_texture_file(&ui, &path) {
                        *st.config_skin_texture.borrow_mut() = path.to_string_lossy().into_owned();
                        sync_secondary_windows_theme(&ui, &st);
                        runtime::persist_app_config_now(&st);
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let msg = if is_en {
                            format!("Texture: {name}")
                        } else {
                            format!("Текстура: {name}")
                        };
                        ui.set_status_text(msg.into());
                    } else {
                        ui.set_status_text(if is_en {
                            "Failed to load texture".into()
                        } else {
                            "Не удалось загрузить текстуру".into()
                        });
                    }
                }
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_reload_skins(move || {
            let loaded =
                skins::load_all_skins(&st.paths.user_themes_dir, &st.paths.bundled_themes_dir);
            let count = loaded.len();
            let wanted = st.config_theme.borrow().clone();
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let active_name = if let Some(ui) = ui_weak.upgrade() {
                if let Some(spec) = skins::resolve_skin_id(&loaded, &wanted) {
                    skins::apply_skin(&ui, spec);
                    *st.config_theme.borrow_mut() = spec.id.clone();
                    let saved_accent = st.config_accent.borrow().clone();
                    if !saved_accent.is_empty() {
                        let _ = skins::apply_accent(&ui, &saved_accent, is_en);
                    }
                    let saved_tex = st.config_skin_texture.borrow().clone();
                    if !saved_tex.is_empty() {
                        let _ = skins::apply_texture_file(&ui, Path::new(&saved_tex));
                    }
                    sync_secondary_windows_theme(&ui, &st);
                    Some(spec.manifest.name.clone())
                } else {
                    None
                }
            } else {
                None
            };

            *st.skins_list.borrow_mut() = loaded;
            sync_skins_and_accents_ui(&st);
            if let Some(ui) = ui_weak.upgrade() {
                let msg = match (is_en, active_name) {
                    (true, Some(name)) => format!("Skins reloaded ({count}) • {name}"),
                    (true, None) => format!("Skins found: {count}"),
                    (false, Some(name)) => format!("Скины обновлены ({count}) • {name}"),
                    (false, None) => format!("Скинов найдено: {count}"),
                };
                ui.set_status_text(msg.into());
            }
        });
    }
}

#[cfg(windows)]
fn clip_blur_rect(
    rect: [f32; 4],
    win_size: (f32, f32),
    corner_radius: f32,
    opacity: f32,
    cast_shadow: bool,
    is_light: bool,
) -> Option<platform_win::BlurRegion> {
    let [x, y, w, h] = rect;
    let (win_w, win_h) = win_size;
    if opacity <= 0.01 || w < 1.0 || h < 1.0 {
        return None;
    }
    let left = x.max(0.0);
    let top = y.max(0.0);
    let right = (x + w).min(win_w);
    let bottom = (y + h).min(win_h);
    let cw = right - left;
    let ch = bottom - top;
    if cw < 1.0 || ch < 1.0 {
        return None;
    }
    Some(platform_win::BlurRegion {
        x: left,
        y: top,
        width: cw,
        height: ch,
        corner_radius,
        opacity,
        cast_shadow,
        is_light,
    })
}

#[cfg(windows)]
struct AppWebInputRouter {
    ui_weak: Weak<MainWindow>,
    state: AppState,
}

#[cfg(windows)]
impl platform_win::WebInputRouter for AppWebInputRouter {
    fn is_web_point(&self, phys_x: i32, phys_y: i32) -> bool {
        let Some(ui) = self.ui_weak.upgrade() else {
            return false;
        };
        if !ui.get_comp_web_canvas() {
            return false;
        }
        if ui.get_cover_lightbox_open()
            || ui.get_signal_path_open()
            || ui.get_omnibox_open()
            || ui.global::<PluginsState>().get_pill_menu_open()
        {
            return false;
        }
        let Some(bounds) = web_bridge::current_web_bounds(&ui, &self.state) else {
            return false;
        };
        if phys_x < bounds.x
            || phys_x >= bounds.x + bounds.width
            || phys_y < bounds.y
            || phys_y >= bounds.y + bounds.height
        {
            return false;
        }

        let s = ui.window().scale_factor().max(0.5);
        let lx = phys_x as f32 / s;
        let ly = phys_y as f32 / s;

        if ui.get_comp_top_opacity() > 0.01 {
            let ty = ui.get_comp_top_y();
            let th = ui.get_comp_top_h();
            if ly >= ty && ly <= ty + th {
                return false;
            }
        }
        if ui.get_comp_task_opacity() > 0.01 {
            let ty = ui.get_comp_task_y();
            let th = ui.get_comp_task_h();
            if ly >= ty && ly <= ty + th {
                return false;
            }
        }
        if ui.get_comp_rdrawer_opacity() > 0.01 {
            let rx = ui.get_comp_rdrawer_x();
            let ry = ui.get_comp_rdrawer_y();
            let rw = ui.get_comp_rdrawer_w();
            let rh = ui.get_comp_rdrawer_h();
            // Включаем 8px перетаскиваемую границу слева от дровера
            if lx >= rx - 8.0 && lx <= rx + rw + 10.0 && ly >= ry && ly <= ry + rh {
                return false;
            }
        }
        if ui.get_comp_lcard_opacity() > 0.01 {
            let cx = ui.get_comp_lcard_x();
            let cy = ui.get_comp_lcard_y();
            let cw = ui.get_comp_lcard_w();
            let ch = ui.get_comp_lcard_h();
            if ch > 1.0 && lx >= cx && lx <= cx + cw && ly >= cy && ly <= cy + ch {
                return false;
            }
        }
        if ui.get_comp_dock_opacity() > 0.01 {
            let dy = ui.get_comp_dock_y();
            if ly >= dy {
                return false;
            }
        }

        true
    }

    fn send_mouse(&self, kind: WebMouseKind, wparam: usize, client_x: i32, client_y: i32) {
        if matches!(kind, WebMouseKind::Move) && (wparam & 0x0013) == 0 {
            let ui_opt = self.ui_weak.upgrade();
            if let Some(ui) = ui_opt {
                let s = ui.window().scale_factor().max(0.5);
                if ui.get_is_fullscreen()
                    && ui.get_comp_web_canvas()
                    && (client_y as f32 / s) <= 8.0
                {
                    self.state.last_top_activity.set(std::time::Instant::now());
                    if !ui.get_top_osd_visible() {
                        ui.set_top_osd_visible(true);
                    }
                }
            }
        }
        self.state
            .web_host
            .send_mouse_input(kind, wparam, client_x, client_y);
    }

    fn set_mouse_over(&self, over: bool) {
        self.state.web_host.set_mouse_over(over);
    }

    fn cursor_id(&self) -> u32 {
        self.state.web_host.cursor_id()
    }

    fn focus_web(&self) {
        self.state.web_host.focus_web();
    }

    fn notify_parent_moved(&self) {
        self.state.web_host.notify_parent_window_position_changed();
    }
}

#[cfg(windows)]
fn attach_compositor_bridge(ui: &MainWindow, state: &AppState) {
    let ui_weak = ui.as_weak();
    let st = state.clone();
    let last_video_visible = Cell::new(false);

    platform_win::set_before_main_render(Some(Box::new(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        let want_video = ui.get_comp_video_visible();
        if last_video_visible.replace(want_video) != want_video {
            platform_win::set_video_visible(want_video);
        }

        let web_canvas = ui.get_comp_web_canvas();
        let bg = ui.global::<opvs_ui::Theme>().get_bg_canvas();
        platform_win::set_web_backdrop(web_canvas, (bg.red(), bg.green(), bg.blue()));
        if web_canvas {
            web_bridge::sync_web_layout(&ui, &st);
        }

        if !want_video && !web_canvas {
            platform_win::hide_all_blur();
            return;
        }

        let win_sz = ui.window().size();
        let win_size = (win_sz.width as f32, win_sz.height as f32);
        let s = ui.window().scale_factor().max(0.5);
        let radius_md = ui.get_comp_radius_md() * s;
        let radius_lg = ui.get_comp_radius_lg() * s;
        let is_light = ui.global::<opvs_ui::Theme>().get_is_light();

        let mut regions = Vec::with_capacity(5);
        if let Some(r) = clip_blur_rect(
            [
                ui.get_comp_rdrawer_x() * s,
                ui.get_comp_rdrawer_y() * s,
                ui.get_comp_rdrawer_w() * s,
                ui.get_comp_rdrawer_h() * s,
            ],
            win_size,
            radius_lg,
            ui.get_comp_rdrawer_opacity(),
            true,
            is_light,
        ) {
            regions.push(r);
        }
        if let Some(r) = clip_blur_rect(
            [
                ui.get_comp_lcard_x() * s,
                ui.get_comp_lcard_y() * s,
                ui.get_comp_lcard_w() * s,
                ui.get_comp_lcard_h() * s,
            ],
            win_size,
            radius_lg,
            ui.get_comp_lcard_opacity(),
            true,
            is_light,
        ) {
            regions.push(r);
        }
        if want_video || ui.get_is_fullscreen() {
            if let Some(r) = clip_blur_rect(
                [
                    0.0,
                    ui.get_comp_top_y() * s,
                    win_size.0,
                    ui.get_comp_top_h() * s,
                ],
                win_size,
                0.0,
                ui.get_comp_top_opacity(),
                false,
                is_light,
            ) {
                regions.push(r);
            }
        }
        if want_video {
            if let Some(r) = clip_blur_rect(
                [
                    0.0,
                    ui.get_comp_dock_y() * s,
                    win_size.0,
                    ui.get_comp_dock_h() * s,
                ],
                win_size,
                0.0,
                ui.get_comp_dock_opacity(),
                false,
                is_light,
            ) {
                regions.push(r);
            }
        }

        if let Some(r) = clip_blur_rect(
            [
                ui.get_comp_omni_x() * s,
                ui.get_comp_omni_y() * s,
                ui.get_comp_omni_w() * s,
                ui.get_comp_omni_h() * s,
            ],
            win_size,
            radius_md,
            ui.get_comp_omni_opacity(),
            true,
            is_light,
        ) {
            regions.push(r);
        }

        platform_win::sync_blur_regions(&regions);
    })));

    platform_win::set_web_router(Some(Box::new(AppWebInputRouter {
        ui_weak: ui.as_weak(),
        state: state.clone(),
    })));
}

fn apply_text_edit_action(bridge: TextEditBridge<'_>, action: &str) {
    bridge.set_cmd_action(action.into());
    bridge.set_cmd_seq(bridge.get_cmd_seq().wrapping_add(1));
}

fn dispatch_text_edit(ui: &MainWindow, action: &str) {
    apply_text_edit_action(ui.global::<TextEditBridge>(), action);
}

fn prompt_text_edit_action(
    en: bool,
    has_text: bool,
    read_only: bool,
    anchor_title: Option<&str>,
) -> Option<&'static str> {
    let has_clipboard = arboard::Clipboard::new()
        .ok()
        .and_then(|mut cb| cb.get_text().ok())
        .map(|t| !t.is_empty())
        .unwrap_or(true);
    let items = vec![
        win_drop::PopupMenuItem::Action {
            id: 1,
            label: if en { "Cut" } else { "Вырезать" }.into(),
            checked: false,
            enabled: !read_only && has_text,
        },
        win_drop::PopupMenuItem::Action {
            id: 2,
            label: if en { "Copy" } else { "Копировать" }.into(),
            checked: false,
            enabled: has_text,
        },
        win_drop::PopupMenuItem::Action {
            id: 3,
            label: if en { "Paste" } else { "Вставить" }.into(),
            checked: false,
            enabled: !read_only && has_clipboard,
        },
        win_drop::PopupMenuItem::Separator,
        win_drop::PopupMenuItem::Action {
            id: 4,
            label: if en {
                "Select All"
            } else {
                "Выделить всё"
            }
            .into(),
            checked: false,
            enabled: has_text,
        },
        win_drop::PopupMenuItem::Action {
            id: 5,
            label: if en { "Clear" } else { "Очистить" }.into(),
            checked: false,
            enabled: !read_only && has_text,
        },
    ];
    let cmd = win_drop::show_popup_menu_for_title(anchor_title, &items)?;
    match cmd {
        1 => Some("cut"),
        2 => Some("copy"),
        3 => Some("paste"),
        4 => Some("select_all"),
        5 => Some("clear"),
        _ => None,
    }
}

fn bind_text_edit_bridge(
    ui: &MainWindow,
    ctrl: &ControlWindow,
    pl: &PlaylistWindow,
    state: &AppState,
) {
    {
        let ui_weak = ui.as_weak();
        let lang = state.config_language.clone();
        ui.global::<TextEditBridge>()
            .on_request_menu(move |has_text, read_only| {
                let ui_weak = ui_weak.clone();
                let lang = lang.clone();
                defer_ui(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    let en = lang.borrow().eq_ignore_ascii_case("en");
                    if let Some(action) = prompt_text_edit_action(en, has_text, read_only, None) {
                        apply_text_edit_action(ui.global::<TextEditBridge>(), action);
                    }
                });
            });
    }
    {
        let ctrl_weak = ctrl.as_weak();
        let lang = state.config_language.clone();
        ctrl.global::<TextEditBridge>()
            .on_request_menu(move |has_text, read_only| {
                let ctrl_weak = ctrl_weak.clone();
                let lang = lang.clone();
                defer_ui(move || {
                    let Some(ctrl) = ctrl_weak.upgrade() else {
                        return;
                    };
                    let en = lang.borrow().eq_ignore_ascii_case("en");
                    if let Some(action) =
                        prompt_text_edit_action(en, has_text, read_only, Some("OPVS Control"))
                    {
                        apply_text_edit_action(ctrl.global::<TextEditBridge>(), action);
                    }
                });
            });
    }
    {
        let pl_weak = pl.as_weak();
        let lang = state.config_language.clone();
        pl.global::<TextEditBridge>()
            .on_request_menu(move |has_text, read_only| {
                let pl_weak = pl_weak.clone();
                let lang = lang.clone();
                defer_ui(move || {
                    let Some(pl) = pl_weak.upgrade() else { return };
                    let en = lang.borrow().eq_ignore_ascii_case("en");
                    if let Some(action) =
                        prompt_text_edit_action(en, has_text, read_only, Some("OPVS Playlist"))
                    {
                        apply_text_edit_action(pl.global::<TextEditBridge>(), action);
                    }
                });
            });
    }
    ui.global::<TextEditBridge>()
        .on_set_omnibox_isolated(move |active| {
            win_drop::set_omnibox_isolated(active);
        });
    for bridge in [
        ui.global::<TextEditBridge>(),
        ctrl.global::<TextEditBridge>(),
        pl.global::<TextEditBridge>(),
    ] {
        bridge.on_focus_delta(move |delta| {
            win_drop::adjust_text_input_focus(delta);
        });
        bridge.on_clear_focus(move || {
            win_drop::clear_text_input_focus();
        });
    }
}

enum WinBridgeEvent {
    Drop(Vec<PathBuf>),
    HotkeyCaptured(win_drop::HotkeyCaptureResult),
    TrayClick(win_drop::TrayClick),
    CloseToTray,
    Minimized,
    MainDeactivated(bool),
    PopupCloseRequested(String),
}

fn install_win_drop_timer(
    ui: &MainWindow,
    state: &AppState,
    drop_tx: Sender<Vec<PathBuf>>,
    drop_rx: Receiver<Vec<PathBuf>>,
    ipc_rx: Receiver<single_instance::InstancePayload>,
    initial_targets: (Vec<PathBuf>, Vec<String>),
) -> Timer {
    const HOOK_POLL_MS: u64 = 50;
    const MAX_HOOK_ATTEMPTS: u32 = 60;

    let ui_weak = ui.as_weak();
    let st = state.clone();
    let (win_tx, win_rx) = std::sync::mpsc::channel::<WinBridgeEvent>();

    let ui_wake = ui_weak.clone();
    let ui_hotkey = ui_weak.clone();
    let ui_media = ui_weak.clone();
    let ui_wake_cap = ui_weak.clone();
    let ui_edit = ui_weak.clone();
    let tx_drop = win_tx.clone();
    let tx_hotkey_cap = win_tx.clone();
    let tx_tray = win_tx.clone();
    let tx_close = win_tx.clone();
    let tx_min = win_tx.clone();
    let tx_main_deact = win_tx.clone();
    let tx_popup_close = win_tx.clone();
    let ui_wake_tray = ui_weak.clone();
    let ui_wake_close = ui_weak.clone();
    let ui_wake_min = ui_weak.clone();

    let media_dedup = Arc::new(Mutex::new(runtime::MediaCommandDedup::default()));
    let on_media_arc: Arc<dyn Fn(win_drop::MediaCommand) + Send + Sync + 'static> =
        Arc::new(move |cmd| {
            let accept = media_dedup
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .should_accept(cmd, Instant::now());
            if !accept {
                return;
            }
            let ui_w = ui_media.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    runtime::dispatch_media_command(&ui, cmd);
                }
            });
        });

    let mut pending_handlers = Some(win_drop::WindowHookHandlers {
        on_drop: Box::new(move |paths| {
            if tx_drop.send(WinBridgeEvent::Drop(paths)).is_ok() {
                let ui_wake = ui_wake.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_wake.upgrade() {
                        ui.window().request_redraw();
                    }
                });
            }
        }),
        on_hotkey: Box::new(move |action| {
            let ui_w = ui_hotkey.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    runtime::dispatch_hotkey_action(&ui, action);
                }
            });
        }),
        on_hotkey_captured: Box::new(move |res| {
            if tx_hotkey_cap
                .send(WinBridgeEvent::HotkeyCaptured(res))
                .is_ok()
            {
                let ui_w = ui_wake_cap.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.window().request_redraw();
                    }
                });
            }
        }),
        on_media_command: on_media_arc,
        on_text_edit: Box::new(move |action| {
            let ui_edit = ui_edit.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_edit.upgrade() {
                    dispatch_text_edit(&ui, action.as_str());
                }
            });
        }),
        on_tray_click: Box::new(move |click| {
            if tx_tray.send(WinBridgeEvent::TrayClick(click)).is_ok() {
                let ui_w = ui_wake_tray.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.window().request_redraw();
                    }
                });
            }
        }),
        on_close_to_tray: Box::new(move || {
            if tx_close.send(WinBridgeEvent::CloseToTray).is_ok() {
                let ui_w = ui_wake_close.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.window().request_redraw();
                    }
                });
            }
        }),
        on_minimized: Box::new(move || {
            if tx_min.send(WinBridgeEvent::Minimized).is_ok() {
                let ui_w = ui_wake_min.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.window().request_redraw();
                    }
                });
            }
        }),
        on_main_deactivated: Box::new(move |activated_own_popup| {
            let _ = tx_main_deact.send(WinBridgeEvent::MainDeactivated(activated_own_popup));
        }),
        on_popup_close_requested: Box::new(move |title| {
            let _ = tx_popup_close.send(WinBridgeEvent::PopupCloseRequested(title));
        }),
    });

    let mut coalescer = single_instance::IpcTargetCoalescer::new();
    if !initial_targets.0.is_empty() || !initial_targets.1.is_empty() {
        coalescer.push(initial_targets.0, initial_targets.1, Instant::now());
    }

    let mut hooks_done = false;
    let mut hook_attempts: u32 = 0;

    if win_drop::main_hwnd() != 0 {
        hooks_done = true;
        win_drop::set_keymap(st.keymap.borrow().clone());
        if let Some(handlers) = pending_handlers.take() {
            if let Err(err) = win_drop::install_window_hooks(handlers) {
                warn!("Win32 hooks unavailable: {err}");
            }
        }
    }

    let timer = Timer::default();
    timer.start(
        TimerMode::Repeated,
        Duration::from_millis(HOOK_POLL_MS),
        move || {
            let _keep_drop_tx = &drop_tx;
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };

            if !hooks_done {
                hook_attempts = hook_attempts.saturating_add(1);
                let hwnd = win_drop::main_hwnd();
                if hwnd != 0 {
                    hooks_done = true;
                    win_drop::set_keymap(st.keymap.borrow().clone());
                    if let Some(handlers) = pending_handlers.take() {
                        if let Err(err) = win_drop::install_window_hooks(handlers) {
                            warn!("Win32 hooks unavailable: {err}");
                        }
                    }
                } else if hook_attempts >= MAX_HOOK_ATTEMPTS {
                    hooks_done = true;
                    pending_handlers.take();
                    warn!("Win32 hooks timed out waiting for main window HWND");
                }
            }

            let now = Instant::now();
            while let Ok(paths) = drop_rx.try_recv() {
                runtime::handle_dropped_paths(&paths, &ui, &st);
            }
            while let Ok(payload) = ipc_rx.try_recv() {
                let (paths, urls, show_window) = payload.into_paths();
                if show_window {
                    restore_main_from_tray(&ui, &st);
                }
                if !paths.is_empty() || !urls.is_empty() {
                    coalescer.push(paths, urls, now);
                }
            }
            if let Some((paths, urls)) = coalescer.take_ready(now) {
                handle_launch_targets(&ui, &st, &paths, &urls);
            }
            while let Ok(ev) = win_rx.try_recv() {
                match ev {
                    WinBridgeEvent::Drop(paths) => {
                        runtime::handle_dropped_paths(&paths, &ui, &st);
                    }
                    WinBridgeEvent::HotkeyCaptured(res) => {
                        runtime::handle_hotkey_captured(&ui, &st, res);
                    }
                    WinBridgeEvent::TrayClick(win_drop::TrayClick::Left) => {
                        restore_main_from_tray(&ui, &st);
                    }
                    WinBridgeEvent::TrayClick(win_drop::TrayClick::Right) => {
                        let ui_w = ui.as_weak();
                        let st_cl = st.clone();
                        defer_ui(move || {
                            let Some(ui) = ui_w.upgrade() else { return };
                            let en = st_cl.config_language.borrow().eq_ignore_ascii_case("en");
                            let has_media =
                                ui.get_has_video() || st_cl.web_store.snapshot().webapp.is_some();
                            let is_playing = ui.get_is_playing();
                            if let Some(action) =
                                win_system::show_tray_context_menu(en, has_media, is_playing)
                            {
                                match action {
                                    win_system::TrayAction::OpenRestore => {
                                        restore_main_from_tray(&ui, &st_cl);
                                    }
                                    win_system::TrayAction::TogglePlay => {
                                        ui.invoke_toggle_play();
                                    }
                                    win_system::TrayAction::Quit => {
                                        quit_app(&ui);
                                    }
                                }
                            }
                        });
                    }
                    WinBridgeEvent::CloseToTray => {
                        hide_main_to_tray(&ui, &st);
                    }
                    WinBridgeEvent::Minimized => {
                        runtime::hide_popups_for_background(&ui, &st);
                        if st.desktop_settings.borrow().pause_on_minimize {
                            runtime::pause_video_if_playing(&ui, &st);
                        }
                    }
                    WinBridgeEvent::MainDeactivated(activated_own_popup) => {
                        runtime::handle_main_deactivated(&ui, &st, activated_own_popup);
                    }
                    WinBridgeEvent::PopupCloseRequested(title) => {
                        runtime::handle_popup_close_requested(&ui, &title);
                    }
                }
            }
        },
    );

    timer
}

fn main() -> Result<()> {
    let log_buffer = LogBuffer::new(300);
    debug_layer::init_logging(log_buffer.clone());

    let raw_cli_args: Vec<String> = std::env::args().skip(1).collect();
    let mut run_post_update_cleanup = false;
    if let Some(action) = mod_updater::parse_updater_cli_args(&raw_cli_args) {
        match action {
            mod_updater::UpdaterCliAction::ApplyPortable {
                staging_dir,
                target_dir,
                parent_pid,
                force_portable,
            } => {
                if let Err(err) = mod_updater::run_portable_update_helper(
                    &staging_dir,
                    &target_dir,
                    parent_pid,
                    force_portable,
                ) {
                    error!("Portable update helper failed: {err:#}");
                    return Err(err);
                }
                return Ok(());
            }
            mod_updater::UpdaterCliAction::PostUpdateCleanup => {
                run_post_update_cleanup = true;
            }
        }
    }

    let cli = single_instance::CliLaunchOptions::from_env();
    let (ipc_tx, ipc_rx) = std::sync::mpsc::channel::<single_instance::InstancePayload>();
    let mut single_instance_server: Option<single_instance::SingleInstanceServer> = None;

    if !cli.new_window {
        let payload = cli.to_ipc_payload();
        match single_instance::acquire_or_forward(&payload, move |incoming| {
            let _ = ipc_tx.send(incoming);
        }) {
            single_instance::SingleInstanceOutcome::ForwardedToExisting => {
                return Ok(());
            }
            single_instance::SingleInstanceOutcome::Primary(server) => {
                single_instance_server = Some(server);
            }
            single_instance::SingleInstanceOutcome::Independent => {}
        }
    }

    let force_portable = cli.force_portable;
    let start_minimized_cli = cli.start_minimized && !cli.has_targets();
    let initial_targets = (cli.paths, cli.urls);

    let paths = AppPaths::resolve(force_portable);
    paths.ensure_writable_dirs();

    if run_post_update_cleanup {
        let cleanup_paths = paths.clone();
        std::thread::spawn(move || {
            mod_updater::cleanup_post_update(&cleanup_paths);
        });
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        mode = paths.mode.as_str(),
        minimized = start_minimized_cli,
        new_window = cli.new_window,
        config = %paths.config_dir.display(),
        data = %paths.data_dir.display(),
        "Starting OPVS (DirectComposition 4-Layer + Studio UI + Hi-Fi Audio + Party P2P + Voice + Web + Plugins + Updater)"
    );

    #[cfg(windows)]
    platform_win::init_platform()?;

    let config = load_app_config(&paths.config_file());
    let init_lang = config.normalized_language();
    let init_en = init_lang == "en";
    let bus = EventBus::new(128);

    let library_store = LibraryStore::new(paths.library_file());
    library_store.set_indexed_folders(&config.indexed_folders);
    let party_store = PartyStore::new();
    party_store.set_english(init_en);
    let party_transport = PartyTransport::new();
    let party_mesh = PartyMesh::new();
    let voice_store = VoiceStore::new();
    voice_store.set_saved_devices(
        config.voice_input_device.clone(),
        config.voice_output_device.clone(),
    );
    let voice_mesh = VoiceMesh::new(voice_store.shared_audio());
    let stream_store = StreamStore::new();
    let stream_mesh = StreamMesh::new();

    let web_blocker = BlockerKind::from_id(&config.web_blocker).unwrap_or_default();
    let web_ext_path = if config.web_extension_path.trim().is_empty() {
        None
    } else {
        Some(config.web_extension_path.clone())
    };
    let thumb_cache_dir = paths.thumb_cache_dir();
    let autoeq_cache_file = paths.autoeq_cache_file();
    let wave_cache_file = paths.data_dir.join("opvs_wave_cache.json");
    let web_store = WebStore::new(paths.data_dir.clone(), web_blocker, web_ext_path);
    let web_host = Rc::new(WebViewHost::new(web_store.clone()));

    let mut manager = ModuleManager::new();
    let is_mod_on = |id: &str| config.enabled_modules.iter().any(|m| m == id);
    manager.register(
        Box::new(LibraryModule::new(library_store.clone())),
        is_mod_on("mod-library"),
        &bus,
    )?;
    manager.register(
        Box::new(PartyModule::new(
            party_store.clone(),
            party_transport.clone(),
        )),
        is_mod_on("mod-party"),
        &bus,
    )?;
    manager.register(
        Box::new(VoiceModule::new(voice_store.clone())),
        is_mod_on("mod-voice"),
        &bus,
    )?;
    manager.register(
        Box::new(P2pStreamModule::new(stream_store.clone())),
        is_mod_on("mod-p2p-stream"),
        &bus,
    )?;
    manager.register(
        Box::new(WebModule::new(web_store.clone())),
        is_mod_on("mod-web"),
        &bus,
    )?;

    let providers = MediaProviderRegistry::new();
    providers::register_builtin_providers(&providers, library_store.clone(), web_store.clone());

    let plugin_manager = PluginManager::new(
        paths.plugins_dir.clone(),
        Some(paths.assets_dir.clone()),
        providers.clone(),
    );
    plugin_manager.attach_event_bus(&bus);
    let _ = plugin_manager.rescan_and_sync(&config.enabled_plugins);

    let manager = Arc::new(Mutex::new(manager));

    // Создаём MainWindow до PlayerEngine, чтобы сразу получить video_child_hwnd (Layer 1).
    let ui = MainWindow::new()?;
    ui.global::<Tr>().set_lang(init_lang.into());

    #[cfg(windows)]
    let video_wid = Some(platform_win::video_child_hwnd()).filter(|w| *w != 0);
    #[cfg(not(windows))]
    let video_wid = None;

    let player = Arc::new(Mutex::new(PlayerEngine::new_with_wid(video_wid)));
    let saved_vmax = config.normalized_volume_max();
    let saved_vol = config.volume.clamp(0.0, saved_vmax);

    let effective_audio_device = {
        let mut p = player.lock().unwrap_or_else(|e| e.into_inner());
        let _ = p.set_volume(saved_vol as f64);
        let eff_dev = audio_bridge::apply_hifi_to_player(&mut p, &config.audio_hifi);
        ui.set_volume_max(saved_vmax);
        ui.set_volume(saved_vol);
        ui.set_media_title(p.state().title.clone().into());
        ui.set_engine_badge(p.backend_info().into());
        ui.set_status_text(if p.is_ready() {
            if init_en {
                "Drop video, FLAC or folder into the window".into()
            } else {
                "Перетащи видео, FLAC или папку в окно".into()
            }
        } else if init_en {
            "Place libmpv-2.dll into assets/ and restart".into()
        } else {
            "Положи libmpv-2.dll в папку assets/ и перезапусти".into()
        });
        eff_dev
    };

    let omnibox_model = Rc::new(VecModel::<OmniboxResultItem>::default());
    let modules_model = Rc::new(VecModel::from(runtime::build_module_items(
        &manager.lock().unwrap_or_else(|e| e.into_inner()),
        init_en,
    )));
    let plugins_model = Rc::new(VecModel::<PluginItem>::default());
    let plugin_settings_model = Rc::new(VecModel::<PluginSettingItem>::default());
    let pill_menu_model = Rc::new(VecModel::<PluginPillMenuRow>::default());
    let catalog_model = Rc::new(VecModel::<CatalogItem>::default());
    let skins_list = Rc::new(RefCell::new(skins::load_all_skins(
        &paths.user_themes_dir,
        &paths.bundled_themes_dir,
    )));
    let skins_model = Rc::new(VecModel::<SkinItem>::default());
    let accents_model = Rc::new(VecModel::<AccentItem>::default());
    let indexed_folders_model = Rc::new(VecModel::<IndexedFolderItem>::default());
    let audio_model = Rc::new(VecModel::<TrackItem>::default());
    let sub_model = Rc::new(VecModel::<TrackItem>::default());
    let chapters_model = Rc::new(VecModel::<ChapterItem>::default());
    let library_model = Rc::new(VecModel::<LibraryItem>::default());
    let library_video_folders_model = Rc::new(VecModel::<FolderTreeItem>::default());
    let library_audio_folders_model = Rc::new(VecModel::<FolderTreeItem>::default());
    let queue_model = Rc::new(VecModel::<LibraryItem>::default());
    let history_model = Rc::new(VecModel::<LibraryItem>::default());
    let party_peers_model = Rc::new(VecModel::<PartyPeerItem>::default());
    let party_chat_model = Rc::new(VecModel::<PartyChatItem>::default());
    let voice_inputs_model = Rc::new(VecModel::<VoiceDeviceItem>::default());
    let voice_outputs_model = Rc::new(VecModel::<VoiceDeviceItem>::default());
    let debug_logs_model = Rc::new(VecModel::<DebugLogItem>::default());
    let playlist_model = Rc::new(VecModel::<PlaylistTrackItem>::default());
    let web_bookmarks_model = Rc::new(VecModel::<WebBookmarkItem>::default());
    let signal_stages_model = Rc::new(VecModel::<SignalStageItem>::default());
    let autoeq_model = Rc::new(VecModel::<AutoEqItem>::default());
    let autoeq_catalog_model = Rc::new(VecModel::<AutoEqCatalogItem>::default());
    let hotkeys_model = Rc::new(VecModel::<HotkeyItem>::default());
    let (drop_tx, drop_rx) = std::sync::mpsc::channel::<Vec<PathBuf>>();
    let (turn_tx, turn_rx) = std::sync::mpsc::channel::<TurnResolveResult>();
    let (web_tx, web_rx) = std::sync::mpsc::channel::<WebTaskResult>();
    let (search_tx, search_rx) = std::sync::mpsc::channel::<SearchEvent>();
    let (audio_asset_tx, audio_asset_rx) =
        std::sync::mpsc::channel::<audio_bridge::AudioAssetResult>();
    let (autoeq_tx, autoeq_rx) = std::sync::mpsc::channel::<autoeq_bridge::AutoEqCatalogEvent>();
    let (updater_tx, updater_rx) = std::sync::mpsc::channel::<runtime::UpdaterEvent>();

    let initial_ice = if !config.ice_servers.is_empty() {
        mod_party::validate_ice_servers(&config.ice_servers)
            .unwrap_or_else(|_| mod_party::default_ice_servers())
    } else if config.turn_settings.mode != TurnMode::Cloudflare {
        mod_party::resolve_ice_servers_blocking(&config.turn_settings, 5)
            .map(|(s, _)| s)
            .unwrap_or_else(|_| mod_party::default_ice_servers())
    } else {
        mod_party::default_ice_servers()
    };
    party_mesh.set_ice_servers(initial_ice.clone(), false);
    voice_mesh.set_ice_servers(initial_ice.clone(), false);
    stream_mesh.set_ice_servers(initial_ice.clone(), false);

    if config.turn_settings.mode == TurnMode::Cloudflare
        && !config.turn_settings.cloudflare_token_id.trim().is_empty()
        && !config.turn_settings.cloudflare_api_token.trim().is_empty()
    {
        let cf_settings = config.turn_settings.clone();
        let tx = turn_tx.clone();
        std::thread::spawn(move || {
            let res = mod_party::resolve_ice_servers_blocking(&cf_settings, 12);
            let _ = tx.send(TurnResolveResult {
                settings: cf_settings,
                result: res,
                silent: true,
            });
        });
    }

    ui.global::<PluginsState>()
        .set_pill_menu_items(ModelRc::from(pill_menu_model.clone()));
    ui.set_omnibox_items(ModelRc::from(omnibox_model.clone()));
    ui.set_modules(ModelRc::from(modules_model.clone()));
    ui.set_indexed_folders(ModelRc::from(indexed_folders_model.clone()));
    ui.set_skins(ModelRc::from(skins_model.clone()));
    ui.set_accents(ModelRc::from(accents_model.clone()));
    ui.set_voice_inputs(ModelRc::from(voice_inputs_model.clone()));
    ui.set_voice_outputs(ModelRc::from(voice_outputs_model.clone()));
    ui.set_library_items(ModelRc::from(library_model.clone()));
    ui.set_library_video_folders(ModelRc::from(library_video_folders_model.clone()));
    ui.set_library_audio_folders(ModelRc::from(library_audio_folders_model.clone()));
    ui.set_queue_items(ModelRc::from(queue_model.clone()));
    ui.set_history_items(ModelRc::from(history_model.clone()));
    ui.set_party_peers(ModelRc::from(party_peers_model.clone()));
    ui.set_party_chat(ModelRc::from(party_chat_model.clone()));
    ui.set_web_bookmarks(ModelRc::from(web_bookmarks_model.clone()));
    ui.set_signal_path_stages(ModelRc::from(signal_stages_model.clone()));
    ui.set_hotkeys(ModelRc::from(hotkeys_model.clone()));

    let pending_max_restore = start_minimized_cli && config.window_geometry.maximized;

    let state = AppState {
        paths,
        force_portable_arg: force_portable,
        desktop_settings: Rc::new(RefCell::new(config.desktop.clone())),
        updates_settings: Rc::new(RefCell::new(config.updates.clone())),
        updater_state: Rc::new(RefCell::new(runtime::UpdaterRuntimeState::default())),
        updater_tx,
        pending_prepared_update: Rc::new(RefCell::new(None)),
        pending_maximize_on_restore: Rc::new(Cell::new(pending_max_restore)),
        player,
        manager,
        plugin_manager,
        providers,
        omnibox_state: Rc::new(RefCell::new(runtime::OmniboxState::default())),
        bus,
        log_buffer,
        library_store,
        party_store,
        party_transport,
        party_mesh,
        voice_store,
        voice_mesh,
        stream_store,
        stream_mesh,
        web_store,
        web_host,
        web_suppress_until: Rc::new(Cell::new(Instant::now())),
        web_pending_sync: Rc::new(RefCell::new(None)),
        omnibox_model,
        modules_model,
        plugins_model,
        plugin_settings_model,
        pill_menu_model,
        catalog_model,
        skins_list,
        skins_model,
        accents_model,
        enabled_plugins: Rc::new(RefCell::new(config.enabled_plugins.clone())),
        active_plugin_task: Rc::new(RefCell::new(None)),
        plugin_task_expires_at: Rc::new(Cell::new(None)),
        active_plugin_pill: Rc::new(RefCell::new(None)),
        active_plugin_watched: Rc::new(RefCell::new(None)),
        last_plugin_playlist_uris: Rc::new(RefCell::new(Vec::new())),
        indexed_folders_model,
        audio_model,
        sub_model,
        chapters_model,
        library_model,
        library_virtual: Rc::new(RefCell::new(runtime::LibraryVirtualState::default())),
        library_video_folders_model,
        library_audio_folders_model,
        video_expanded_folders: Rc::new(RefCell::new(HashSet::new())),
        audio_expanded_folders: Rc::new(RefCell::new(HashSet::new())),
        queue_model,
        history_model,
        party_peers_model,
        party_chat_model,
        party_chat_unread: Rc::new(RefCell::new(runtime::ChatUnreadState::default())),
        voice_inputs_model,
        voice_outputs_model,
        debug_logs_model,
        playlist_model,
        playlist_title: Rc::new(RefCell::new(String::new())),
        playlist_win: Rc::new(RefCell::new(None)),
        control_win: Rc::new(RefCell::new(None)),
        debug_win: Rc::new(RefCell::new(None)),
        chat_toast_win: Rc::new(RefCell::new(None)),
        popup_windows: Rc::new(RefCell::new(runtime::PopupWindowsState::default())),
        web_bookmarks: Rc::new(RefCell::new(config.web_bookmarks.clone())),
        web_bookmarks_model,
        signal_stages_model,
        autoeq_model,
        autoeq_catalog_model,
        autoeq_catalog: Rc::new(RefCell::new(autoeq_bridge::AutoEqCatalogState::load(
            autoeq_cache_file,
        ))),
        autoeq_tx,
        turn_tx,
        web_tx,
        search_tx,
        audio_asset_tx,
        audio_assets: Rc::new(RefCell::new(audio_bridge::AudioAssetLoader::new(
            wave_cache_file,
        ))),
        thumbs: Rc::new(RefCell::new(thumb_bridge::ThumbManager::new(
            thumb_cache_dir,
        ))),
        scrub_preview: Rc::new(RefCell::new(ScrubPreviewEngine::new())),
        current_audio_bit_depth: Rc::new(Cell::new(None)),
        config_language: Rc::new(RefCell::new(init_lang.to_string())),
        config_theme: Rc::new(RefCell::new(config.theme.clone())),
        config_accent: Rc::new(RefCell::new(config.accent.clone())),
        config_skin_texture: Rc::new(RefCell::new(config.skin_texture.clone())),
        turn_settings: Rc::new(RefCell::new(config.turn_settings.clone())),
        last_custom_turn_mode: Rc::new(RefCell::new(config.last_custom_turn_mode.clone())),
        own_ice_servers: Rc::new(RefCell::new(initial_ice.clone())),
        active_ice_servers: Rc::new(RefCell::new(initial_ice)),
        current_path: Rc::new(RefCell::new(String::new())),
        last_direct_stream_url: Rc::new(RefCell::new(None)),
        last_top_activity: Rc::new(Cell::new(Instant::now())),
        last_dock_activity: Rc::new(Cell::new(Instant::now())),
        saved_win_state: Rc::new(RefCell::new(None)),
        window_geometry: Rc::new(RefCell::new(config.window_geometry.clone())),
        ui_layout: Rc::new(RefCell::new(config.ui_layout.clone())),
        audio_hifi: Rc::new(RefCell::new(config.audio_hifi.clone())),
        keymap: Rc::new(RefCell::new(config.keymap.clone())),
        hotkeys_model,
        hotkey_runtime: Rc::new(RefCell::new(runtime::HotkeyRuntimeState::default())),
        effective_audio_device: Rc::new(RefCell::new(effective_audio_device)),
        active_cue: Rc::new(RefCell::new(None)),
        click_seq: Rc::new(Cell::new(0)),
        user_volume: Rc::new(Cell::new(saved_vol)),
        volume_max: Rc::new(Cell::new(saved_vmax)),
        step_hold: Rc::new(RefCell::new(StepHoldState::default())),
        ducking_mult: Rc::new(Cell::new(1.0)),
        guest_stream_session: Rc::new(RefCell::new(GuestStreamSession::default())),
    };

    bind_skin_handlers(&ui, &state);
    bind_desktop_handlers(&ui, &state);
    bind_layout_handlers(&ui, &state);
    #[cfg(windows)]
    attach_compositor_bridge(&ui, &state);
    runtime::sync_turn_ui(&ui, &state, None);
    runtime::sync_omnibox_pill(&ui, &state);
    runtime::sync_all_ui(&ui, &state);
    ui.set_active_nav(1);

    let control_ui = ControlWindow::new()?;
    skins::sync_theme_to_control(&ui, &control_ui);
    let _ = runtime::bind_control_and_context_menu(&ui, &control_ui, &state);

    let playlist_ui = PlaylistWindow::new()?;
    runtime::sync_playlist_window_theme(&ui, &playlist_ui);
    runtime::bind_playlist_window(&ui, &playlist_ui, &state, drop_tx.clone());

    let debug_ui = DebugWindow::new()?;
    let chat_toast_ui = ChatToastWindow::new()?;
    runtime::bind_popup_windows(&ui, &debug_ui, &chat_toast_ui, &state);

    runtime::bind_ui_handlers(&ui, &state);
    bind_text_edit_bridge(&ui, &control_ui, &playlist_ui, &state);
    let timers = runtime::start_timers(
        &ui,
        &state,
        turn_rx,
        web_rx,
        search_rx,
        audio_asset_rx,
        autoeq_rx,
        updater_rx,
    );
    let drop_timer = install_win_drop_timer(&ui, &state, drop_tx, drop_rx, ipc_rx, initial_targets);

    if let Some((w, h)) = config.window_geometry.valid_size() {
        ui.window().set_size(PhysicalSize::new(w, h));
    }
    if let Some((x, y)) = config.window_geometry.valid_position() {
        ui.window().set_position(PhysicalPosition::new(x, y));
    }
    if start_minimized_cli {
        hide_main_to_tray(&ui, &state);
    } else {
        if config.window_geometry.maximized {
            let ui_weak_max = ui.as_weak();
            Timer::single_shot(Duration::from_millis(290), move || {
                if let Some(ui) = ui_weak_max.upgrade() {
                    if !ui.get_is_fullscreen() && !ui.get_is_mini() {
                        ui.window().set_maximized(true);
                        ui.set_is_maximized(true);
                    }
                }
            });
        }
        ui.show()?;
    }
    slint::run_event_loop_until_quit()?;
    let _ = ui.hide();

    #[cfg(windows)]
    {
        platform_win::set_before_main_render(None);
        platform_win::set_web_router(None);
    }

    if let Some(server) = single_instance_server.take() {
        server.shutdown();
    }
    win_system::remove_tray_icon(win_drop::main_hwnd());
    runtime::hide_all_popup_windows(&state);
    let _ = debug_ui.hide();
    let _ = chat_toast_ui.hide();
    let _ = control_ui.hide();
    let _ = playlist_ui.hide();
    timers.stop();
    drop_timer.stop();

    let cur = state.current_path.borrow().clone();
    if !cur.is_empty() && state.library_store.is_active() {
        let m = state
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics();
        state
            .library_store
            .update_progress(&cur, m.position, m.duration);
    }

    let enabled_modules = state
        .manager
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .list()
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(m, _)| m.id.to_string())
        .collect();
    let web_stats = state.web_store.adblock().stats();
    let voice_snap = state.voice_store.snapshot();
    let raw_vmax = state.volume_max.get();
    let final_vmax = if raw_vmax.is_finite() {
        raw_vmax.clamp(50.0, 130.0)
    } else {
        100.0
    };
    let raw_vol = state.user_volume.get();
    let final_vol = if raw_vol.is_finite() {
        raw_vol.clamp(0.0, final_vmax)
    } else {
        100.0_f32.min(final_vmax)
    };
    let final_cfg = AppConfig {
        language: state.config_language.borrow().clone(),
        theme: state.config_theme.borrow().clone(),
        accent: state.config_accent.borrow().clone(),
        skin_texture: state.config_skin_texture.borrow().clone(),
        volume: final_vol,
        volume_max: final_vmax,
        enabled_modules,
        enabled_plugins: state.enabled_plugins.borrow().clone(),
        turn_settings: state.turn_settings.borrow().clone(),
        last_custom_turn_mode: state.last_custom_turn_mode.borrow().clone(),
        ice_servers: state.own_ice_servers.borrow().clone(),
        web_blocker: web_stats.active_blocker.as_str().to_string(),
        web_extension_path: web_stats.extension_path.unwrap_or_default(),
        web_bookmarks: state.web_bookmarks.borrow().clone(),
        indexed_folders: state.library_store.indexed_folders(),
        window_geometry: state.window_geometry.borrow().clone(),
        desktop: state.desktop_settings.borrow().clone(),
        updates: state.updates_settings.borrow().clone(),
        ui_layout: state.ui_layout.borrow().clone(),
        audio_hifi: state.audio_hifi.borrow().clone(),
        keymap: state.keymap.borrow().clone(),
        voice_input_device: voice_snap.selected_input,
        voice_output_device: voice_snap.selected_output,
        ..config
    };
    save_app_config(&state.paths.config_file(), &final_cfg);

    state.updater_state.borrow().cancel_all();
    state.audio_assets.borrow_mut().cancel_current();
    state.scrub_preview.borrow_mut().shutdown();
    state.thumbs.borrow_mut().shutdown();
    state.plugin_manager.shutdown();
    state.providers.shutdown();
    state.library_store.shutdown_indexer();
    state.web_host.shutdown();

    if state.stream_mesh.is_active() {
        state.stream_mesh.stop();
        runtime::flush_stream_signals(
            &state.stream_mesh,
            &state.party_store,
            &state.party_transport,
        );
    }
    if state.voice_mesh.is_active() {
        state.voice_mesh.stop();
        runtime::flush_voice_signals(
            &state.voice_mesh,
            &state.party_store,
            &state.party_transport,
        );
    }
    if state.party_mesh.is_active() {
        state.party_mesh.stop();
        runtime::flush_party_signals(
            &state.party_mesh,
            &state.party_store,
            &state.party_transport,
        );
    }
    state.voice_store.stop_audio();
    state.party_transport.disconnect();
    state
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shutdown();

    let prepared_update = state.pending_prepared_update.borrow_mut().take();
    drop((debug_ui, chat_toast_ui, control_ui, playlist_ui, ui, state));

    #[cfg(windows)]
    platform_win::shutdown_platform();

    if let Some(prepared) = prepared_update {
        if let Err(err) = mod_updater::spawn_prepared_update(&prepared) {
            error!("Failed to launch prepared OPVS update: {err:#}");
        }
    }

    Ok(())
}
