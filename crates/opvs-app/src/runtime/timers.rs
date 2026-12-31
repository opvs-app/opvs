use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use mod_audio::{is_hires_audio, is_lossless_codec, SignalPath};
use mod_p2p_stream::{MeshRole, StreamEvent};
use mod_party::{
    RtcChannel, RtcSignalPayload, SyncCommand, TransportStatus, WatchShareKind,
    DEFAULT_PEER_TIMEOUT_MS,
};
use mod_voice::step_ducking_multiplier;
use opvs_core::{OpvsEvent, SearchEvent};
use opvs_player::{is_opening_title, MediaChapter, MediaQuality, MediaTrack};
use opvs_ui::{
    ChapterItem, ControlState, DebugLogItem, MainWindow, PlaylistState, PluginsState,
    SignalStageItem, TrackItem,
};
use slint::{Color, ComponentHandle, Timer, TimerMode};
use tracing::{error, info, warn};

use super::control_panel::handle_autoeq_catalog_event;
use super::net_handlers::{
    broadcast_sync, flush_party_signals, flush_stream_signals, flush_voice_signals,
    is_guest_locked, is_safe_http_url, open_direct_stream, p2p_viewer_peer_ids,
    publish_room_envelope, remote_peer_ids, restore_own_ice_servers, stop_p2p_stream,
};
use super::playback::{
    apply_sync_command, do_seek_relative, reset_ab_loop_if_active, sync_speed_across_windows,
};
use super::playlist::{
    advance_playlist_auto, sync_playlist_audio, sync_playlist_playing, sync_playlist_ui,
};
use super::ui_sync::{
    current_route_label, format_debug_telemetry, persist_app_config_now, sync_indexer_ui,
    sync_library_ui, sync_p2p_ui, sync_party_ui, sync_turn_ui, sync_voice_ui, sync_web_ui,
    update_progress_in_models,
};
use super::updates::{
    handle_adblock_lists_result, handle_updater_event, poll_adblock_auto_update,
    poll_app_auto_check, AdBlockAutoUpdateScheduler, AppAutoCheckScheduler, UpdaterEvent,
};
use crate::audio_bridge::{
    build_live_signal_path, format_audio_tech_line, rgba_to_slint_image, AudioAssetResult,
};
use crate::autoeq_bridge::AutoEqCatalogEvent;
use crate::web_bridge::{self, UrlRoute};
use crate::{
    format_time, format_tray_tooltip, win_drop, win_system, AppState, GuestStreamSession,
    TurnResolveResult, WebTaskResult,
};

const PLAYHEAD_TICK_MS: u64 = 16;
const PLAYHEAD_SNAP_ERR_SEC: f64 = 0.45;
const PLAYHEAD_MAX_DT_SEC: f64 = 0.10;
const STATUS_TOAST_MS: u64 = 3000;
const STATUS_ERROR_MS: u64 = 4500;
const FAST_EOF_WINDOW_MS: u64 = 1000;
const MAX_FAST_EOF_STREAK: u8 = 5;

type WebUiSig = (
    Option<String>,
    bool,
    bool,
    bool,
    bool,
    String,
    usize,
    u64,
    usize,
);

/// Автоматически сбрасывает временные уведомления `status-text`,
/// чтобы старый статус не залипал под названием трека.
struct StatusAutoClear {
    last_text: String,
    shown_at: Option<Instant>,
}

impl StatusAutoClear {
    fn new() -> Self {
        Self {
            last_text: String::new(),
            shown_at: None,
        }
    }

    fn is_error_like(text: &str) -> bool {
        let low = text.to_lowercase();
        low.contains("ошибк")
            || low.contains("не найден")
            || low.contains("неверн")
            || low.contains("потеряна")
            || low.contains("исключил")
            || low.contains("не удалось")
            || low.contains("error")
            || low.contains("not found")
            || low.contains("invalid")
            || low.contains("lost connection")
            || low.contains("kicked")
            || low.contains("failed")
    }

    fn poll(&mut self, current: &str, default_text: &str, now: Instant) -> Option<String> {
        if current.is_empty() || current == default_text {
            self.last_text = current.to_string();
            self.shown_at = None;
            return None;
        }
        if current != self.last_text {
            self.last_text = current.to_string();
            self.shown_at = Some(now);
            return None;
        }
        let ttl = if Self::is_error_like(current) {
            Duration::from_millis(STATUS_ERROR_MS)
        } else {
            Duration::from_millis(STATUS_TOAST_MS)
        };
        if self
            .shown_at
            .map(|t| now.saturating_duration_since(t) >= ttl)
            .unwrap_or(false)
        {
            self.last_text = default_text.to_string();
            self.shown_at = None;
            return Some(default_text.to_string());
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoAdvanceDecision {
    None,
    Advance,
    LimitReached,
}

/// Управляет автопереключением треков по реальному `eof-reached` из `libmpv`
/// (с защитой от повторного срабатывания на одной загрузке и бесконечного круга пустых файлов).
struct AutoAdvanceGuard {
    handled_epoch: Option<u64>,
    fast_eof_streak: u8,
    last_advance_at: Option<Instant>,
}

impl AutoAdvanceGuard {
    fn new() -> Self {
        Self {
            handled_epoch: None,
            fast_eof_streak: 0,
            last_advance_at: None,
        }
    }

    fn reset(&mut self) {
        self.handled_epoch = None;
        self.fast_eof_streak = 0;
        self.last_advance_at = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        file_loaded: bool,
        eof_reached: bool,
        intended_playing: bool,
        load_epoch: u64,
        pos_fallback: bool,
        repeat_one: bool,
        locked: bool,
        now: Instant,
    ) -> AutoAdvanceDecision {
        let fast_window = Duration::from_millis(FAST_EOF_WINDOW_MS);
        if !eof_reached && !pos_fallback {
            if self.handled_epoch == Some(load_epoch) {
                self.handled_epoch = None;
            }
            if file_loaded
                && self
                    .last_advance_at
                    .is_some_and(|t| now.saturating_duration_since(t) >= fast_window)
            {
                self.fast_eof_streak = 0;
            }
        }

        if repeat_one || locked || !intended_playing {
            return AutoAdvanceDecision::None;
        }
        if !((file_loaded && eof_reached) || pos_fallback) {
            return AutoAdvanceDecision::None;
        }
        if self.handled_epoch == Some(load_epoch) {
            return AutoAdvanceDecision::None;
        }

        self.handled_epoch = Some(load_epoch);
        let within_fast_window = self
            .last_advance_at
            .is_some_and(|t| now.saturating_duration_since(t) < fast_window);
        self.fast_eof_streak = if within_fast_window {
            self.fast_eof_streak.saturating_add(1)
        } else {
            1
        };
        if self.fast_eof_streak > MAX_FAST_EOF_STREAK {
            return AutoAdvanceDecision::LimitReached;
        }
        self.last_advance_at = Some(now);
        AutoAdvanceDecision::Advance
    }
}

/// Плавный 60 FPS интерполятор позиции воспроизведения с фазовой подстройкой (PLL)
/// к опорным замерам `libmpv` — без дёрганья по 200-мс тикам и без отскоков назад.
struct PlayheadSmoother {
    initialized: bool,
    playing: bool,
    current_pos: f64,
    duration: f64,
    rate_corr: f64,
    last_tick: Instant,
    last_ui_pos: Option<f32>,
    last_shown_sec: Option<u64>,
    last_shown_dur_sec: Option<u64>,
    track_key: (String, Option<usize>),
}

impl PlayheadSmoother {
    fn new() -> Self {
        Self {
            initialized: false,
            playing: false,
            current_pos: 0.0,
            duration: 0.0,
            rate_corr: 1.0,
            last_tick: Instant::now(),
            last_ui_pos: None,
            last_shown_sec: None,
            last_shown_dur_sec: None,
            track_key: (String::new(), None),
        }
    }

    fn reset(&mut self) {
        self.initialized = false;
        self.playing = false;
        self.current_pos = 0.0;
        self.duration = 0.0;
        self.rate_corr = 1.0;
        self.last_tick = Instant::now();
        self.last_ui_pos = None;
        self.last_shown_sec = None;
        self.last_shown_dur_sec = None;
        self.track_key = (String::new(), None);
    }

    fn clamp_pos(&self, pos: f64) -> f64 {
        let p = pos.max(0.0);
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }

    /// Детектирует прямой внешний `ui.set_position(...)` (seek, рестарт, смена трека).
    fn sync_external_jump(&mut self, ui_pos: f32, now: Instant) {
        if let Some(prev) = self.last_ui_pos {
            if (ui_pos - prev).abs() > 1e-3 {
                self.current_pos = self.clamp_pos(ui_pos as f64);
                self.rate_corr = 1.0;
                self.last_tick = now;
                self.last_ui_pos = Some(ui_pos);
                self.last_shown_sec = None;
            }
        }
    }

    /// Принимает опорную позицию из 200-мс опроса `libmpv` и плавно сводит дрейф.
    fn sync_anchor(
        &mut self,
        mpv_pos: f64,
        duration: f64,
        playing: bool,
        track_key: (String, Option<usize>),
        now: Instant,
    ) -> f64 {
        let track_changed = self.track_key != track_key;
        let dur_changed = (self.duration - duration).abs() > 0.5;
        self.duration = duration.max(0.0);
        self.track_key = track_key;

        let target = self.clamp_pos(mpv_pos);
        if !self.initialized || track_changed || dur_changed || !playing {
            self.current_pos = target;
            self.rate_corr = 1.0;
            self.playing = playing;
            self.initialized = true;
            self.last_tick = now;
            if track_changed || !playing {
                self.last_shown_sec = None;
            }
            if track_changed {
                self.last_shown_dur_sec = None;
            }
            return self.current_pos;
        }

        let err = target - self.current_pos;
        if err.abs() > PLAYHEAD_SNAP_ERR_SEC || !self.playing {
            self.current_pos = target;
            self.rate_corr = 1.0;
            self.last_shown_sec = None;
        } else {
            // Плавный PLL: не прыгаем назад, мягко корректируем темп движения полоски
            self.rate_corr = (1.0 + err * 2.5).clamp(0.82, 1.18);
        }
        self.playing = true;
        self.last_tick = now;
        self.current_pos
    }

    /// Продвигает полоску на очередном 16-мс кадре.
    fn step(&mut self, base_speed: f64, now: Instant) -> Option<f64> {
        if !self.initialized || !self.playing {
            return None;
        }
        let dt = now
            .saturating_duration_since(self.last_tick)
            .as_secs_f64()
            .min(PLAYHEAD_MAX_DT_SEC);
        self.last_tick = now;
        if dt <= 0.0 {
            return None;
        }
        let spd = if base_speed.is_finite() && base_speed > 0.05 {
            base_speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        self.current_pos = self.clamp_pos(self.current_pos + dt * spd * self.rate_corr);
        Some(self.current_pos)
    }

    fn mark_ui_pos(&mut self, pos: f32) {
        self.last_ui_pos = Some(pos);
    }

    fn take_changed_sec(&mut self, pos: f64) -> Option<u64> {
        let sec = pos.max(0.0).floor() as u64;
        if self.last_shown_sec == Some(sec) {
            None
        } else {
            self.last_shown_sec = Some(sec);
            Some(sec)
        }
    }

    fn take_changed_dur_sec(&mut self, dur: f64) -> Option<u64> {
        let sec = dur.max(0.0).floor() as u64;
        if self.last_shown_dur_sec == Some(sec) {
            None
        } else {
            self.last_shown_dur_sec = Some(sec);
            Some(sec)
        }
    }
}

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

fn tr<'a>(en: bool, en_text: &'a str, ru_text: &'a str) -> &'a str {
    if en {
        en_text
    } else {
        ru_text
    }
}

fn current_playback_rate(ui: &MainWindow) -> f64 {
    let rate = ui.global::<ControlState>().get_playback_speed() as f64;
    if rate.is_finite() && (0.25..=4.0).contains(&rate) {
        rate
    } else {
        1.0
    }
}

fn sync_web_ui_if_changed(ui: &MainWindow, st: &AppState, last_sig: &mut Option<WebUiSig>) {
    let snap = st.web_store.snapshot();
    let ab = st.web_store.adblock().stats();
    let en = is_en(st);
    let mod_on = match st.manager.try_lock() {
        Ok(m) => m.is_enabled("mod-web"),
        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner().is_enabled("mod-web"),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
    .unwrap_or(true);
    let whitelisted = snap
        .active_url
        .as_deref()
        .map(|u| st.web_store.adblock().is_host_whitelisted(u))
        .unwrap_or(false);
    let bm_active = ui.get_web_bookmarked();
    let bm_count = st.web_bookmarks.borrow().len();

    let unchanged = last_sig.as_ref().is_some_and(|prev| {
        prev.0 == snap.active_url
            && prev.1 == en
            && prev.2 == mod_on
            && prev.3 == whitelisted
            && prev.4 == bm_active
            && prev.5 == ab.active_blocker.as_str()
            && prev.6 == ab.rules
            && prev.7 == ab.blocked
            && prev.8 == bm_count
    });
    if unchanged {
        return;
    }

    *last_sig = Some((
        snap.active_url,
        en,
        mod_on,
        whitelisted,
        bm_active,
        ab.active_blocker.as_str().to_string(),
        ab.rules,
        ab.blocked,
        bm_count,
    ));
    sync_web_ui(ui, st);
}

fn format_rate_khz(rate: u32) -> String {
    let khz = rate as f64 / 1000.0;
    if (khz - khz.round()).abs() < 0.05 {
        format!("{:.0} kHz", khz.round())
    } else {
        format!("{khz:.1} kHz")
    }
}

pub(crate) struct AppTimers {
    metrics: Timer,
    p2p_voice: Timer,
    playhead: Timer,
}

impl AppTimers {
    pub(crate) fn stop(&self) {
        self.playhead.stop();
        self.p2p_voice.stop();
        self.metrics.stop();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_timers(
    ui: &MainWindow,
    st: &AppState,
    turn_rx: Receiver<TurnResolveResult>,
    web_rx: Receiver<WebTaskResult>,
    search_rx: Receiver<SearchEvent>,
    audio_asset_rx: Receiver<AudioAssetResult>,
    autoeq_rx: Receiver<AutoEqCatalogEvent>,
    updater_rx: Receiver<UpdaterEvent>,
) -> AppTimers {
    let smoother = Rc::new(RefCell::new(PlayheadSmoother::new()));

    // 1. Таймер (200 мс): TURN, AdBlock-задачи, StatePing, таймлайн, дорожки, Signal Path, EventBus, OSD и дебаггер
    let metrics = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        let smoother = Rc::clone(&smoother);
        let mut app_auto_sched = AppAutoCheckScheduler::new(Instant::now());

        let mut last_audio: Vec<MediaTrack> = Vec::new();
        let mut last_subs: Vec<MediaTrack> = Vec::new();
        let mut last_chapters: Vec<MediaChapter> = Vec::new();
        let mut last_active_ch: i64 = -2;
        let mut last_quality = MediaQuality::default();
        let mut last_quality_bits: Option<u8> = None;
        let mut last_quality_gen: u64 = u64::MAX;
        let mut last_signal_path: Option<SignalPath> = None;
        let mut last_web_ui_sig: Option<WebUiSig> = None;
        let mut last_log_ver: u64 = u64::MAX;
        let mut last_idx_ver: u64 = u64::MAX;
        let mut last_idx_scanning = false;
        let mut last_debug_open = false;
        let mut last_ui_scale: f32 = 1.0;
        let mut last_ping_sent = Instant::now();
        let mut last_broadcast_path = String::new();
        let mut was_remote_multi_audio = false;
        let mut was_track_playing = false;
        let mut auto_advance = AutoAdvanceGuard::new();
        let mut progress_tick: u8 = 0;
        let mut last_progress_path = String::new();
        let mut guest_live_speed: f64 = 1.0;
        let mut last_bus_playing: Option<bool> = None;
        let mut last_bus_media_key: (String, String, bool) = (String::new(), String::new(), false);
        let mut last_bus_pos: Option<f64> = None;
        let mut last_bus_progress_sent: Option<Instant> = None;
        let mut last_bus_room: (bool, String, usize) = (false, String::new(), 0);
        let mut last_tray_tip = String::new();
        let mut status_autoclear = StatusAutoClear::new();
        let mut adblock_auto_sched = AdBlockAutoUpdateScheduler::new(Instant::now());
        let mut last_adblock_auto_poll = Instant::now();

        metrics.start(TimerMode::Repeated, Duration::from_millis(200), move || {
            let Some(ui) = ui_weak.upgrade() else { return };

            if !ui.get_is_mini() && !ui.get_is_fullscreen() {
                            let win = ui.window();
                            if !win.is_minimized() {
                                let is_max = win.is_maximized();
                                if ui.get_is_maximized() != is_max {
                                    ui.set_is_maximized(is_max);
                                }
                                let mut geom = st.window_geometry.borrow_mut();
                                geom.maximized = is_max;
                                if !is_max {
                                    let sz = win.size();
                                    let pos = win.position();
                                    if (380..=7680).contains(&sz.width)
                                        && (220..=4320).contains(&sz.height)
                                        && (-4000..=8000).contains(&pos.x)
                                        && (-2000..=4000).contains(&pos.y)
                                    {
                                        geom.width = sz.width;
                                        geom.height = sz.height;
                                        geom.x = Some(pos.x);
                                        geom.y = Some(pos.y);
                                    }
                                }
                            }
                        }

                        {
                            let ps = ui.global::<PlaylistState>();
                            let track_pl = ps.get_is_detached() && ps.get_is_visible();
                            let cs = ui.global::<ControlState>();
                            let track_ctrl = cs.get_is_detached() && ui.get_control_panel_open();
                            if track_pl || track_ctrl {
                                let mut layout = st.ui_layout.borrow_mut();
                                if track_pl {
                                    if let Some(pl) =
                                        st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade())
                                    {
                                        let pl_ps = pl.global::<PlaylistState>();
                                        layout.playlist_window.detached = true;
                                        layout.playlist_window.pinned = pl_ps.get_is_pinned();
                                        let raw_op = pl_ps.get_opacity_pct();
                                        if raw_op.is_finite() {
                                            layout.playlist_window.opacity_pct = raw_op.clamp(25.0, 100.0);
                                        }
                                        let win = pl.window();
                                        if !win.is_minimized() {
                                            let sz = win.size();
                                            let pos = win.position();
                                            if (240..=7680).contains(&sz.width)
                                                && (180..=4320).contains(&sz.height)
                                                && (-4000..=8000).contains(&pos.x)
                                                && (-2000..=4000).contains(&pos.y)
                                            {
                                                let g = &mut layout.playlist_window.geometry;
                                                g.width = sz.width;
                                                g.height = sz.height;
                                                g.x = Some(pos.x);
                                                g.y = Some(pos.y);
                                                g.maximized = false;
                                            }
                                        }
                                    }
                                }
                                if track_ctrl {
                                    if let Some(ctrl) =
                                        st.control_win.borrow().as_ref().and_then(|w| w.upgrade())
                                    {
                                        let ctrl_cs = ctrl.global::<ControlState>();
                                        layout.control_window.detached = true;
                                        layout.control_window.pinned = ctrl_cs.get_is_pinned();
                                        let raw_op = ctrl_cs.get_opacity_pct();
                                        if raw_op.is_finite() {
                                            layout.control_window.opacity_pct = raw_op.clamp(25.0, 100.0);
                                        }
                                        let win = ctrl.window();
                                        if !win.is_minimized() {
                                            let sz = win.size();
                                            let pos = win.position();
                                            if (240..=7680).contains(&sz.width)
                                                && (180..=4320).contains(&sz.height)
                                                && (-4000..=8000).contains(&pos.x)
                                                && (-2000..=4000).contains(&pos.y)
                                            {
                                    let g = &mut layout.control_window.geometry;
                                    g.width = sz.width;
                                    g.height = sz.height;
                                    g.x = Some(pos.x);
                                    g.y = Some(pos.y);
                                    g.maximized = false;
                                }
                            }
                        }
                    }
                }
            }

            // Автообновление библиотеки и статуса Настроек при окончании скана / событиях notify
            let idx_st = st.library_store.indexer().status();
            if idx_st.version != last_idx_ver || idx_st.scanning != last_idx_scanning {
                last_idx_ver = idx_st.version;
                last_idx_scanning = idx_st.scanning;
                sync_indexer_ui(&ui, &st);
                sync_library_ui(&ui, &st);
            }

            // Обновляем карточки плагинов (runtime-ошибки/провайдеры), только когда секция открыта
                        if ui.get_right_drawer_open()
                            && ui.get_right_drawer_mode() == 0
                            && ui.get_settings_section() == 8
                        {
                            super::plugins::sync_plugins_ui(&ui, &st);
                        }

            // Синхронизируем состояние окна дебаггера с Win32-хуком (для Esc)
            let dbg_open = ui.get_debug_open();
            if dbg_open != last_debug_open {
                win_drop::set_debug_open_flag(dbg_open);
                last_debug_open = dbg_open;
            }

            let cur_scale = ui.global::<opvs_ui::Theme>().get_ui_scale();
            if (cur_scale - last_ui_scale).abs() > 0.005 {
                last_ui_scale = cur_scale;
                if let Some(pl) = st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade()) {
                    pl.global::<opvs_ui::Theme>().set_ui_scale(cur_scale);
                }
                if let Some(ctrl) = st.control_win.borrow().as_ref().and_then(|w| w.upgrade()) {
                    ctrl.global::<opvs_ui::Theme>().set_ui_scale(cur_scale);
                }
                super::popups::sync_popup_windows_theme(&ui, &st);
            }

            sync_playlist_audio(&ui, &st, ui.get_volume(), ui.get_is_muted());

            // Готовые результаты фоновой проверки/генерации TURN-настроек
            while let Ok(ev) = turn_rx.try_recv() {
                if !ev.silent {
                    ui.set_turn_busy(false);
                }
                match ev.result {
                    Ok((servers, msg)) => {
                        *st.turn_settings.borrow_mut() = ev.settings;
                        *st.own_ice_servers.borrow_mut() = servers.clone();
                        persist_app_config_now(&st);

                        let snap = st.party_store.snapshot();
                        let is_guest_in_room = snap.in_room && !snap.is_host;
                        if !is_guest_in_room {
                            *st.active_ice_servers.borrow_mut() = servers.clone();
                            if snap.in_room && snap.is_host {
                                if let Ok(turn_env) = st.party_store.send_turn_config(&servers) {
                                    if let Err(err) = st.party_transport.publish(&turn_env) {
                                        warn!("Failed to publish TURN_CONFIG to WSS: {err}");
                                    }
                                }
                            }
                            st.party_mesh.set_ice_servers(servers.clone(), true);
                            st.voice_mesh.set_ice_servers(servers.clone(), true);
                            st.stream_mesh.set_ice_servers(servers.clone(), true);
                            flush_party_signals(
                                &st.party_mesh,
                                &st.party_store,
                                &st.party_transport,
                            );
                            flush_voice_signals(
                                &st.voice_mesh,
                                &st.party_store,
                                &st.party_transport,
                            );
                            flush_stream_signals(
                                &st.stream_mesh,
                                &st.party_store,
                                &st.party_transport,
                            );
                        }

                        sync_turn_ui(&ui, &st, Some(&msg));
                        if ev.silent {
                            info!("Background TURN refresh: {msg}");
                        } else {
                            ui.set_status_text(msg.into());
                        }
                    }
                    Err(err) => {
                        let msg = format!("{err}");
                        warn!("Failed to apply TURN settings: {msg}");
                        if !ev.silent {
                            ui.set_turn_status(msg.clone().into());
                            ui.set_status_text(format!("TURN: {msg}").into());
                        }
                    }
                }
            }

            // Фоновые задачи mod-web (скачивание AdGuard MV3 и обновление фильтр-листов)
            while let Ok(ev) = web_rx.try_recv() {
                let en = is_en(&st);
                match ev {
                    WebTaskResult::BlockerSelected { blocker, result } => {
                                            ui.set_web_busy(false);
                                            super::updates::set_adblock_busy_ui(
                                                &ui,
                                                st.web_store.adblock().is_lists_update_busy(),
                                            );
                        match result {
                            Ok(ext_path) => {
                                if let Some(ref p) = ext_path {
                                    st.web_host.attach_extension_live(p);
                                }
                                persist_app_config_now(&st);
                                sync_web_ui(&ui, &st);
                                let msg = if en {
                                    format!("Activated {}", blocker.display_name())
                                } else {
                                    format!("Активирован {}", blocker.display_name())
                                };
                                ui.set_status_text(msg.into());
                            }
                            Err(err) => {
                                warn!("mod-web: blocker install failed: {err}");
                                sync_web_ui(&ui, &st);
                                ui.set_status_text(format!("AdBlock: {err}").into());
                            }
                        }
                    }
                    WebTaskResult::ListsUpdated { result, silent } => {
                        handle_adblock_lists_result(
                            &ui,
                            &st,
                            &mut adblock_auto_sched,
                            result,
                            silent,
                        );
                    }
                }
            }

            while let Ok(ev) = updater_rx.try_recv() {
                handle_updater_event(&ui, &st, &mut app_auto_sched, ev);
            }

            if last_adblock_auto_poll.elapsed() >= Duration::from_secs(5) {
                last_adblock_auto_poll = Instant::now();
                poll_adblock_auto_update(&ui, &st, &mut adblock_auto_sched);
                poll_app_auto_check(&ui, &st, &mut app_auto_sched);
            }

            // Фоновые задачи каталога AutoEQ (индекс INDEX.md и скачивание ParametricEQ.txt)
            while let Ok(ev) = autoeq_rx.try_recv() {
                handle_autoeq_catalog_event(&ui, &st, ev);
            }

            // Эталонный StatePing от инициатора Syncplay раз в 2 секунды + событие комнаты для плагинов
            let snap_now = st.party_store.snapshot();
            let room_key = (
                snap_now.in_room,
                snap_now.room_id.clone(),
                snap_now.peers.len(),
            );
            if room_key != last_bus_room {
                last_bus_room = room_key.clone();
                st.bus.publish(OpvsEvent::RoomStateChanged {
                    in_room: room_key.0,
                    room_id: room_key.1,
                    peer_count: room_key.2,
                });
            }

            let shared_syncplay = snap_now.is_in_shared_watch()
                && snap_now.is_watch_host()
                && matches!(
                    snap_now.active_watch_offer.as_ref().map(|o| o.kind),
                    Some(WatchShareKind::SyncplayLocal | WatchShareKind::SyncplayStream)
                );

            if shared_syncplay
                && ui.get_has_video()
                && !ui.get_is_stopped()
                && last_ping_sent.elapsed() >= Duration::from_secs(2)
            {
                if let Ok(p) = st.player.try_lock() {
                    let m = p.metrics();
                    broadcast_sync(
                        &st,
                        SyncCommand::StatePing {
                            position: m.position,
                            paused: m.paused,
                            rate: current_playback_rate(&ui),
                            seq: 0,
                        },
                    );
                }
                last_ping_sent = Instant::now();
            }

            // Уведомление комнаты о смене локального файла (только в Shared SyncplayLocal)
            let cur_path_now = st.current_path.borrow().clone();
            if cur_path_now.is_empty() {
                last_broadcast_path.clear();
            } else if cur_path_now != last_broadcast_path {
                last_broadcast_path = cur_path_now.clone();
                let is_shared_local = snap_now.is_in_shared_watch()
                    && matches!(
                        snap_now.active_watch_offer.as_ref().map(|o| o.kind),
                        Some(WatchShareKind::SyncplayLocal)
                    );
                if is_shared_local {
                    let title = Path::new(&cur_path_now)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or(cur_path_now);
                    broadcast_sync(
                        &st,
                        SyncCommand::MediaChanged {
                            title,
                            duration: 0.0,
                        },
                    );
                }
            }

            if dbg_open {
                let (win_i, ply_i, mod_i) = format_debug_telemetry(&ui, &st);
                ui.set_debug_window_info(win_i.into());
                ui.set_debug_player_info(ply_i.into());
                ui.set_debug_modules_info(mod_i.into());

                let ver = st.log_buffer.version();
                if ver != last_log_ver {
                    let entries = st.log_buffer.snapshot();
                    let items: Vec<DebugLogItem> = entries
                        .into_iter()
                        .rev()
                        .map(|e| DebugLogItem {
                            time: format!("+{:06.1}s", e.uptime_sec).into(),
                            level: e.level.into(),
                            text: format!("{}: {}", e.target, e.message).into(),
                        })
                        .collect::<Vec<_>>();
                    st.debug_logs_model.set_vec(items);
                    last_log_ver = ver;
                }
            }

            let video_canvas = ui.get_active_nav() == 0
                            && ui.get_has_video()
                            && !ui.get_is_audio_mode()
                            && !ui.get_is_stopped();
                        let web_top_autohide =
                            ui.get_web_active() && ui.get_active_nav() == 0 && ui.get_is_fullscreen();
                        let top_can_hide = (video_canvas || web_top_autohide)
                            && !ui.get_right_drawer_open()
                            && !ui.get_room_card_open()
                            && !ui.get_omnibox_open()
                            && !ui.get_party_invite_visible()
                            && !ui.get_party_chat_toast_visible();
            if top_can_hide
                && ui.get_top_osd_visible()
                && st.last_top_activity.get().elapsed() >= Duration::from_millis(1500)
            {
                ui.set_top_osd_visible(false);
            }

            let pill_menu_open = ui.global::<PluginsState>().get_pill_menu_open();
            let dock_can_hide = video_canvas
                            && !ui.get_right_drawer_open()
                            && !ui.get_signal_path_open()
                            && !pill_menu_open;
            if dock_can_hide
                && ui.get_dock_osd_visible()
                && st.last_dock_activity.get().elapsed() >= Duration::from_millis(1500)
            {
                ui.set_dock_osd_visible(false);
            }

            {
                let en = is_en(&st);
                let default_status = if !ui.get_has_video() {
                    String::new()
                } else if ui.get_is_stopped() {
                    tr(en, "Stopped", "Остановлено").to_string()
                } else if ui.get_is_audio_mode() {
                    ui.get_audio_artist().to_string()
                } else {
                    String::new()
                };
                let cur_status = ui.get_status_text();
                let now_status = Instant::now();
                if let Some(reset_to) =
                    status_autoclear.poll(cur_status.as_str(), &default_status, now_status)
                {
                    ui.set_status_text(reset_to.into());
                }
                if st
                    .party_chat_unread
                    .borrow_mut()
                    .poll_toast_expired(now_status)
                    && ui.get_party_chat_toast_visible()
                {
                    ui.set_party_chat_toast_visible(false);
                }
            }

            let next_tray_tip = if ui.get_has_video() || ui.get_web_active() {
                format_tray_tooltip(ui.get_media_title().as_str())
            } else {
                "OPVS".to_string()
            };
            if next_tray_tip != last_tray_tip {
                let hwnd = win_drop::main_hwnd();
                                if hwnd != 0 {
                                    win_system::update_tray_tooltip(hwnd, &next_tray_tip);
                                    last_tray_tip = next_tray_tip;
                                }
                            }

                            let smtc_snap = super::hotkeys::build_smtc_snapshot(&ui);
                            win_drop::update_smtc(&smtc_snap);

                            if !ui.get_has_video() {
                smoother.borrow_mut().reset();
                if ui.get_has_scrub_preview() || !last_progress_path.is_empty() {
                    ui.set_has_scrub_preview(false);
                    st.scrub_preview.borrow_mut().clear();
                }
                guest_live_speed = 1.0;
                was_track_playing = false;
                auto_advance.reset();
                last_progress_path.clear();
                last_bus_pos = None;
                last_bus_progress_sent = None;
                ui.global::<PluginsState>().set_pill_menu_open(false);
                if !last_bus_media_key.1.is_empty() {
                    last_bus_media_key = (String::new(), String::new(), false);
                    if !ui.get_web_active() {
                        st.bus.publish(OpvsEvent::MediaChanged {
                            title: String::new(),
                            uri: String::new(),
                            duration: 0.0,
                            is_audio: false,
                        });
                    }
                }
                if last_bus_playing == Some(true) {
                    last_bus_playing = Some(false);
                    st.bus
                        .publish(OpvsEvent::PlaybackStateChanged { playing: false });
                }
                sync_playlist_playing(&ui, &st, false);
                if last_signal_path.is_some() {
                    last_signal_path = None;
                    ui.set_signal_path_tier("".into());
                    ui.set_signal_path_summary("".into());
                    st.signal_stages_model.set_vec(Vec::new());
                }
                sync_web_ui_if_changed(&ui, &st, &mut last_web_ui_sig);
                return;
            }

            // В режиме Stop декодер остановлен и аудиовыход освобождён —
            // не затираем длительность, обложку и сцену до следующего Play.
            if ui.get_is_stopped() {
                smoother.borrow_mut().reset();
                was_track_playing = false;
                auto_advance.reset();
                sync_playlist_playing(&ui, &st, false);
                sync_web_ui_if_changed(&ui, &st, &mut last_web_ui_sig);
                return;
            }

            let mut advance_playlist_next = false;
            let mut hit_fast_eof_limit = false;

            if let Ok(p) = st.player.try_lock() {
                let m = p.metrics();
                let is_p2p_guest =
                    st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest;

                let cue_range = st.active_cue.borrow().as_ref().and_then(|cue| {
                    let tr = cue.current_track()?;
                    Some((tr.start_sec, tr.duration_sec))
                });

                let mut pos_fallback = false;
                let (display_pos, display_dur) = if let Some((start_sec, opt_dur)) = cue_range {
                    let dur = opt_dur.unwrap_or_else(|| (m.duration - start_sec).max(0.0));
                    let rel = if dur > 0.0 {
                        (m.position - start_sec).clamp(0.0, dur)
                    } else {
                        (m.position - start_sec).max(0.0)
                    };
                    pos_fallback =
                        dur > 0.5 && m.paused && was_track_playing && rel >= dur - 0.35;
                    was_track_playing = !m.paused;
                    (rel, dur)
                } else if is_p2p_guest {
                    was_track_playing = false;
                    auto_advance.reset();
                    st.guest_stream_session
                        .borrow_mut()
                        .effective_timeline(m.position, m.duration)
                } else {
                    pos_fallback = m.duration > 1.0
                        && m.paused
                        && was_track_playing
                        && m.position >= m.duration - 0.45;
                    was_track_playing = !m.paused;
                    (m.position, m.duration)
                };

                let now = Instant::now();
                if !is_p2p_guest {
                    match auto_advance.poll(
                        m.file_loaded,
                        m.eof_reached,
                        m.intended_playing,
                        m.load_epoch,
                        pos_fallback,
                        ui.get_repeat_mode() == 1,
                        cue_range.is_none() && is_guest_locked(&st.party_store),
                        now,
                    ) {
                        AutoAdvanceDecision::None => {}
                        AutoAdvanceDecision::Advance => advance_playlist_next = true,
                        AutoAdvanceDecision::LimitReached => hit_fast_eof_limit = true,
                    }
                }

                let cue_idx = st.active_cue.borrow().as_ref().map(|c| c.current_index);
                let track_key = (st.current_path.borrow().clone(), cue_idx);
                let (smooth_pos, changed_sec, changed_dur) = {
                    let mut sm = smoother.borrow_mut();
                    sm.sync_external_jump(ui.get_position(), now);
                    let pos = sm.sync_anchor(display_pos, display_dur, !m.paused, track_key, now);
                    sm.mark_ui_pos(pos as f32);
                    let sec = sm.take_changed_sec(pos);
                    let dsec = sm.take_changed_dur_sec(display_dur);
                    (pos, sec, dsec)
                };

                ui.set_position(smooth_pos as f32);
                ui.set_duration(display_dur as f32);
                if changed_sec.is_some() {
                    ui.set_pos_text(format_time(smooth_pos).into());
                }
                if changed_dur.is_some() {
                    ui.set_dur_text(format_time(display_dur).into());
                }
                ui.set_is_playing(!m.paused);
                ui.set_is_muted(m.muted);
                sync_playlist_playing(&ui, &st, !m.paused);

                // Публикуем события плеера в EventBus для подписанных Luau-плагинов
                let bus_title = ui.get_media_title().to_string();
                let bus_uri = st.current_path.borrow().clone();
                let bus_audio = ui.get_is_audio_mode();
                let media_key = (bus_title.clone(), bus_uri.clone(), bus_audio);
                if media_key != last_bus_media_key {
                    last_bus_media_key = media_key;
                    last_bus_pos = Some(display_pos);
                    last_bus_progress_sent = None;
                    st.bus.publish(OpvsEvent::MediaChanged {
                        title: bus_title.clone(),
                        uri: bus_uri.clone(),
                        duration: display_dur,
                        is_audio: bus_audio,
                    });
                } else {
                    if let Some(prev_pos) = last_bus_pos {
                        if (display_pos - prev_pos).abs() > 2.0 {
                            st.bus.publish(OpvsEvent::Seeked {
                                position: display_pos,
                            });
                            last_bus_progress_sent = None;
                        }
                    }
                    last_bus_pos = Some(display_pos);
                }

                let playing_now = !m.paused;
                if last_bus_playing != Some(playing_now) {
                    last_bus_playing = Some(playing_now);
                    st.bus.publish(OpvsEvent::PlaybackStateChanged {
                        playing: playing_now,
                    });
                }

                if playing_now
                    && display_dur > 0.0
                    && last_bus_progress_sent
                        .map(|t| t.elapsed() >= Duration::from_secs(3))
                        .unwrap_or(true)
                {
                    last_bus_progress_sent = Some(Instant::now());
                    st.bus.publish(OpvsEvent::PlaybackProgress {
                        title: bus_title,
                        uri: bus_uri,
                        position: display_pos,
                        duration: display_dur,
                        is_audio: bus_audio,
                    });
                }

                if is_p2p_guest && !m.paused {
                    let target_speed = if m.demuxer_cache_duration > 0.35 {
                        (1.0 + (m.demuxer_cache_duration - 0.20) * 0.14).clamp(1.03, 1.15)
                    } else if m.demuxer_cache_duration < 0.18 {
                        1.0
                    } else {
                        guest_live_speed
                    };
                    if (target_speed - guest_live_speed).abs() > 0.008
                                            && p.set_speed(target_speed).is_ok()
                                        {
                                            guest_live_speed = target_speed;
                                        }
                } else if (guest_live_speed - 1.0).abs() > 0.001 {
                    let _ = p.set_speed(1.0);
                    guest_live_speed = 1.0;
                }

                let q = p.quality_info();
                let cur_bits = st.current_audio_bit_depth.get();
                let cur_gen = st.audio_assets.borrow().generation();
                if q != last_quality || cur_bits != last_quality_bits || cur_gen != last_quality_gen
                {
                    if ui.get_is_audio_mode() {
                        let snap = p.audio_path_snapshot();
                        let lossless = is_lossless_codec(&snap.source_codec);
                        let eff_bits = if lossless {
                            cur_bits.or(snap.source_bits_hint)
                        } else {
                            None
                        };
                        let is_hires = if snap.source_rate > 0 {
                            is_hires_audio(&snap.source_codec, snap.source_rate, eff_bits)
                        } else {
                            q.is_hires
                        };
                        let badge = if is_hires {
                            "Hi-Res".to_string()
                        } else if !snap.source_codec.is_empty() {
                            snap.source_codec.clone()
                        } else {
                            q.badge.clone()
                        };
                        let line1 = if snap.source_rate > 0 {
                            let rate_str = format_rate_khz(snap.source_rate);
                            match eff_bits {
                                Some(bits) => format!("{bits}-bit · {rate_str}"),
                                None => rate_str,
                            }
                        } else {
                            q.line1.clone()
                        };
                        ui.set_quality_badge(badge.into());
                        ui.set_quality_line1(line1.into());
                        ui.set_quality_line2(q.line2.clone().into());
                        ui.set_quality_hires(is_hires);
                    } else {
                        ui.set_quality_badge(q.badge.clone().into());
                        ui.set_quality_line1(q.line1.clone().into());
                        ui.set_quality_line2(q.line2.clone().into());
                        ui.set_quality_hires(false);
                    }
                    last_quality = q;
                    last_quality_bits = cur_bits;
                    last_quality_gen = cur_gen;
                }

                // Живой Signal Path для карточки тракта в PlayerBar и AudioStage
                let sig = build_live_signal_path(&p, st.current_audio_bit_depth.get());
                if last_signal_path.as_ref() != Some(&sig) {
                    ui.set_signal_path_tier(sig.tier.badge().into());
                    ui.set_signal_path_summary(sig.summary.clone().into());
                    st.signal_stages_model.set_vec(
                        sig.stages
                            .iter()
                            .map(|s| SignalStageItem {
                                label: s.label.clone().into(),
                                detail: s.detail.clone().into(),
                                lossless: s.lossless,
                            })
                            .collect::<Vec<_>>(),
                    );
                    last_signal_path = Some(sig);
                }

                let cur_for_prog = st.current_path.borrow().clone();
                if cur_for_prog != last_progress_path {
                    last_progress_path = cur_for_prog;
                    progress_tick = 1;
                } else {
                    progress_tick = (progress_tick + 1) % 10;
                    if progress_tick == 0
                                                                && m.duration > 1.0
                                                                && cue_range.is_none()
                                                                && !is_p2p_guest
                                                                && !cur_for_prog.is_empty()
                                                                && st.library_store.is_active()
                                                            {
                                            st.library_store
                                                .update_progress(&cur_for_prog, m.position, m.duration);
                                            update_progress_in_models(&st, &cur_for_prog, m.position, m.duration);
                                        }
                }

                let (audio, subs) = p.tracks();
                let remote_multi_audio = st.stream_mesh.is_active()
                    && st.stream_mesh.role() == MeshRole::Guest
                    && st.guest_stream_session.borrow().multi_audio;
                if was_remote_multi_audio && !remote_multi_audio {
                    last_audio.clear();
                }
                was_remote_multi_audio = remote_multi_audio;

                if !remote_multi_audio && audio != last_audio {
                    st.audio_model.set_vec(
                        audio
                            .iter()
                            .map(|t| TrackItem {
                                id: t.id as i32,
                                label: t.label.clone().into(),
                                selected: t.selected,
                            })
                            .collect::<Vec<_>>(),
                    );
                    last_audio = audio;
                }
                if subs != last_subs {
                    st.sub_model.set_vec(
                        subs.iter()
                            .map(|t| TrackItem {
                                id: t.id as i32,
                                label: t.label.clone().into(),
                                selected: t.selected,
                            })
                            .collect::<Vec<_>>(),
                    );
                    last_subs = subs;
                }

                let chapters = p.chapters();
                if chapters != last_chapters || m.current_chapter != last_active_ch {
                    let is_op = chapters
                        .iter()
                        .find(|c| c.index == m.current_chapter)
                        .map(|c| is_opening_title(&c.title))
                        .unwrap_or(false);
                    ui.set_skip_op_visible(is_op);

                    st.chapters_model.set_vec(
                        chapters
                            .iter()
                            .map(|c| ChapterItem {
                                index: c.index as i32,
                                title: c.title.clone().into(),
                                time_label: format_time(c.start_sec).into(),
                                active: c.index == m.current_chapter,
                            })
                            .collect::<Vec<_>>(),
                    );
                    last_chapters = chapters;
                    last_active_ch = m.current_chapter;
                }
            }

            if hit_fast_eof_limit {
                let en = is_en(&st);
                warn!(
                    "Auto-advance stopped after {MAX_FAST_EOF_STREAK} consecutive instant EOF tracks"
                );
                ui.set_status_text(
                    tr(
                        en,
                        "Auto-skip paused: too many empty tracks in a row",
                        "Автопереключение остановлено: подряд слишком много пустых треков",
                    )
                    .into(),
                );
            } else if advance_playlist_next && advance_playlist_auto(&ui, &st) {
                was_track_playing = false;
            }

            sync_web_ui_if_changed(&ui, &st, &mut last_web_ui_sig);
        });
    }

    // 2. Быстрый сетевой и медиа-таймер (35 мс): Step-hold, AudioAssets, Thumbs, ScrubPreview, Plugins, WebView2, PartyMesh + WSS, RTT, WebRTC и Ducking
    let p2p_voice = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        let mut was_voice_active = false;
        let mut last_p2p_key: (bool, bool, bool, usize) = (false, false, false, 0);
        let mut last_wss_status: Option<TransportStatus> = None;
        let mut last_route: &'static str = "WSS";
        let mut last_rtt_ping = Instant::now();
        let mut sync_speed: f64 = 1.0;
        let mut last_pinned = false;

        p2p_voice.start(TimerMode::Repeated, Duration::from_millis(35), move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    let en = is_en(&st);

                    let cur_pinned = ui.get_is_pinned();
                    if cur_pinned != last_pinned {
                        last_pinned = cur_pinned;
                        let _ = win_drop::set_window_topmost_by_title("OPVS", cur_pinned);
                    }

            // Плавная перемотка при удержании кнопок «Пред.» / «След.» (> 350 мс)
            let hold_seek_delta = {
                let mut hold = st.step_hold.borrow_mut();
                if hold.dir != 0 {
                    if let Some(pressed_at) = hold.pressed_at {
                        let elapsed = pressed_at.elapsed();
                        if elapsed >= Duration::from_millis(350) {
                            let ready = hold
                                .last_seek_at
                                .map(|t| t.elapsed() >= Duration::from_millis(160))
                                .unwrap_or(true);
                            if ready {
                                hold.did_seek = true;
                                hold.last_seek_at = Some(Instant::now());
                                let step = if elapsed >= Duration::from_millis(2500) {
                                    6.0
                                } else {
                                    2.5
                                };
                                Some((hold.dir as f64) * step)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(delta) = hold_seek_delta {
                st.last_dock_activity.set(Instant::now());
                do_seek_relative(&ui, &st, delta, "step_hold_seek");
            }

            // Фоновые обложки, теги и двухслойные текстуры Waveform
            let active_gen = st.audio_assets.borrow().generation();
            while let Ok(asset) = audio_asset_rx.try_recv() {
                match asset {
                    AudioAssetResult::Metadata { generation, meta } => {
                        if generation != active_gen {
                            continue;
                        }
                        let is_cue = st.active_cue.borrow().is_some();
                        if let Some(meta) = meta {
                            st.current_audio_bit_depth.set(meta.bit_depth);
                            if !meta.codec.eq_ignore_ascii_case("AAC/ALAC") {
                                ui.set_quality_hires(is_hires_audio(
                                    &meta.codec,
                                    meta.sample_rate,
                                    meta.bit_depth,
                                ));
                            }
                            if !is_cue {
                                if !meta.title.is_empty() {
                                    ui.set_media_title(meta.title.clone().into());
                                }
                                ui.set_audio_artist(meta.artist.clone().into());
                                ui.set_audio_album(meta.album.clone().into());
                            } else {
                                if ui.get_audio_artist().is_empty() && !meta.artist.is_empty() {
                                    ui.set_audio_artist(meta.artist.clone().into());
                                }
                                if ui.get_audio_album().is_empty() && !meta.album.is_empty() {
                                    ui.set_audio_album(meta.album.clone().into());
                                }
                            }
                            ui.set_audio_tech_line(format_audio_tech_line(&meta).into());
                            if let Some(cover) = meta.cover {
                                if let Some(img) =
                                    rgba_to_slint_image(&cover.rgba, cover.width, cover.height)
                                {
                                    let [r, g, b] = cover.ambient_rgb;
                                    ui.set_audio_cover(img);
                                    ui.set_has_audio_cover(true);
                                    ui.set_audio_ambient_color(Color::from_rgb_u8(r, g, b));
                                } else {
                                    ui.set_has_audio_cover(false);
                                }
                            } else {
                                ui.set_has_audio_cover(false);
                            }
                        } else {
                            st.current_audio_bit_depth.set(None);
                            if !is_cue {
                                ui.set_audio_artist("".into());
                                ui.set_audio_album("".into());
                            }
                            ui.set_audio_tech_line("".into());
                            ui.set_has_audio_cover(false);
                        }
                    }
                    AudioAssetResult::Waveform {
                        generation,
                        bins,
                        width,
                        height,
                        bg_rgba,
                        fg_rgba,
                    } => {
                        if generation != active_gen {
                            continue;
                        }
                        st.audio_assets
                            .borrow_mut()
                            .set_active_bins(generation, bins);
                        if let (Some(bg_img), Some(fg_img)) = (
                            rgba_to_slint_image(&bg_rgba, width, height),
                            rgba_to_slint_image(&fg_rgba, width, height),
                        ) {
                            ui.set_waveform_bg(bg_img);
                            ui.set_waveform_fg(fg_img);
                            ui.set_has_waveform(true);
                        }
                    }
                    AudioAssetResult::WaveformUnavailable { generation } => {
                        if generation != active_gen {
                            continue;
                        }
                        st.audio_assets.borrow_mut().clear_active_bins(generation);
                        ui.set_has_waveform(false);
                    }
                }
            }

            st.thumbs.borrow_mut().tick(&st.library_model);
            if let Some(frame) = st.scrub_preview.borrow_mut().poll_ready() {
                if ui.get_has_video()
                    && !ui.get_is_audio_mode()
                    && !ui.get_is_stopped()
                    && !ui.get_is_mini()
                {
                    if let Some(img) = rgba_to_slint_image(&frame.rgba, frame.width, frame.height) {
                        ui.set_scrub_preview_frame(img);
                        ui.set_has_scrub_preview(true);
                    }
                }
            }
            super::search::tick_omnibox(&ui, &st, &search_rx);
            super::plugins::poll_plugin_actions(&ui, &st);
            web_bridge::poll_web_events(&ui, &st);
            web_bridge::sync_web_layout(&ui, &st);
            super::popups::sync_popup_windows_ui(&ui, &st);

            // Прямые замеры RTT из PartyMesh (приоритетнее облачного WSS)
            let p2p_rtts = st.party_mesh.peer_rtts();
            let mut party_ui_dirty = st.party_store.apply_p2p_rtts(&p2p_rtts);
            let mut peers_sync_needed = false;

            // Входящие E2EE-конверты из P2P PartyMesh и Dual-Active WSS (дубли режет seen_nonces)
            let incoming_p2p = st.party_mesh.drain_incoming();
            let incoming_wss = st.party_transport.drain_incoming();
            for env in incoming_p2p.into_iter().chain(incoming_wss) {
                match st.party_store.handle_incoming(&env) {
                    Ok(outcome) => {
                        let is_pure_signal = outcome.rtc_signal.is_some();
                        let is_pure_ping = outcome.reply_pong.is_some();
                        if !is_pure_signal && !is_pure_ping {
                            party_ui_dirty = true;
                        }
                        if outcome.reply_hello {
                            peers_sync_needed = true;
                            if let Ok(reply) = st.party_store.hello_envelope() {
                                let _ = st.party_transport.publish(&reply);
                            }
                            let snap_h = st.party_store.snapshot();
                            if snap_h.is_host {
                                let host_ice = st.active_ice_servers.borrow().clone();
                                if let Ok(turn_env) = st.party_store.send_turn_config(&host_ice) {
                                    let _ = st.party_transport.publish(&turn_env);
                                }
                            }
                            // Если мы инициатор активного совместного просмотра — повторяем приглашение позднему гостю
                            if snap_h.is_watch_host() {
                                let (pos, paused) = if ui.get_has_video() && !ui.get_is_stopped() {
                                    st.player
                                        .try_lock()
                                        .ok()
                                        .map(|p| {
                                            let m = p.metrics();
                                            (Some(m.position), Some(m.paused))
                                        })
                                        .unwrap_or((None, None))
                                } else {
                                    (None, None)
                                };
                                if let Some(offer_env) =
                                    st.party_store.hosted_watch_offer_envelope(pos, paused)
                                {
                                    publish_room_envelope(&st, &offer_env);
                                }
                            } else if let Some(join_env) =
                                st.party_store.watch_join_state_envelope()
                            {
                                publish_room_envelope(&st, &join_env);
                            }
                        }
                        if let Some(offer) = outcome.watch_offer_received {
                                                    party_ui_dirty = true;
                                                    if st.stream_mesh.is_active()
                                                        && st.stream_mesh.role() == MeshRole::Host
                                                        && !st.party_store.snapshot().is_watch_host()
                                                    {
                                                        stop_p2p_stream(&ui, &st, false);
                                                    }
                                                    st.last_top_activity.set(Instant::now());
                                                    ui.set_top_osd_visible(true);
                                                    let msg = if en {
                                                        format!("Watch invite from {}: {}", offer.host_nickname, offer.title)
                                                    } else {
                                                        format!("{} приглашает: {}", offer.host_nickname, offer.title)
                                                    };
                                                    ui.set_status_text(msg.into());
                                                }
                                                if outcome.watch_session_ended.is_some() {
                                                    party_ui_dirty = true;
                                                    if st.stream_mesh.is_active()
                                                        && (st.stream_mesh.role() == MeshRole::Guest
                                                            || !st.party_store.snapshot().is_watch_host())
                                                    {
                                                        stop_p2p_stream(&ui, &st, false);
                                                    }
                                                    if (sync_speed - 1.0).abs() > 0.001
                                                        || (current_playback_rate(&ui) - 1.0).abs() > 0.001
                                                    {
                                                        let _ = st
                                                            .player
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner())
                                                            .set_speed(1.0);
                                                        sync_speed = 1.0;
                                                        sync_speed_across_windows(&ui, &st, 1.0);
                                                    }
                                                    ui.set_status_text(
                                                        tr(
                                                            en,
                                                            "Shared watch ended (Solo mode)",
                                                            "Совместный просмотр завершён (раздельный режим)",
                                                        )
                                                        .into(),
                                                    );
                                                }
                        if outcome.watch_state_changed {
                            party_ui_dirty = true;
                            peers_sync_needed = true;
                            let snap_w = st.party_store.snapshot();
                            if snap_w.is_watch_host() {
                                let has_other_watchers = snap_w.peers.iter().any(|p| {
                                    p.peer_id != snap_w.local_peer_id
                                        && p.watch_session_id.is_some()
                                });
                                if has_other_watchers {
                                    if let Some(offer) = snap_w.active_watch_offer.as_ref() {
                                        match offer.kind {
                                            WatchShareKind::WebTheater => {
                                                let _ = st.web_host.request_sync_state();
                                            }
                                            WatchShareKind::SyncplayLocal
                                            | WatchShareKind::SyncplayStream => {
                                                if ui.get_has_video() && !ui.get_is_stopped() {
                                                    if let Ok(p) = st.player.try_lock() {
                                                        let m = p.metrics();
                                                        broadcast_sync(
                                                            &st,
                                                            SyncCommand::StatePing {
                                                                position: m.position,
                                                                paused: m.paused,
                                                                rate: current_playback_rate(&ui),
                                                                seq: 0,
                                                            },
                                                        );
                                                    }
                                                }
                                            }
                                            WatchShareKind::P2pStream => {}
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(pong) = outcome.reply_pong {
                            let _ = st.party_transport.publish(&pong);
                        }
                        if let Some(host_ice) = outcome.turn_config {
                            if *st.active_ice_servers.borrow() != host_ice {
                                let cnt = host_ice.len();
                                *st.active_ice_servers.borrow_mut() = host_ice.clone();
                                st.party_mesh.set_ice_servers(host_ice.clone(), true);
                                st.voice_mesh.set_ice_servers(host_ice.clone(), true);
                                st.stream_mesh.set_ice_servers(host_ice, true);
                                flush_party_signals(
                                    &st.party_mesh,
                                    &st.party_store,
                                    &st.party_transport,
                                );
                                flush_voice_signals(
                                    &st.voice_mesh,
                                    &st.party_store,
                                    &st.party_transport,
                                );
                                flush_stream_signals(
                                    &st.stream_mesh,
                                    &st.party_store,
                                    &st.party_transport,
                                );
                                let msg = if en {
                                    format!("Received TURN pool from host ({cnt} servers)")
                                } else {
                                    format!("Получен TURN-пул от хоста ({cnt} серв.)")
                                };
                                ui.set_status_text(msg.into());
                            }
                        }
                        if let Some(sig) = outcome.rtc_signal {
                            let is_stream_channel = matches!(
                                sig.payload,
                                RtcSignalPayload::Offer {
                                    channel: RtcChannel::Stream,
                                    ..
                                } | RtcSignalPayload::Answer {
                                    channel: RtcChannel::Stream,
                                    ..
                                } | RtcSignalPayload::IceCandidate {
                                    channel: RtcChannel::Stream,
                                    ..
                                } | RtcSignalPayload::Hangup {
                                    channel: RtcChannel::Stream
                                }
                            );
                            if is_stream_channel {
                                let is_stream_offer = matches!(
                                    sig.payload,
                                    RtcSignalPayload::Offer {
                                        channel: RtcChannel::Stream,
                                        ..
                                    }
                                );
                                let joined_p2p = {
                                    let snap_s = st.party_store.snapshot();
                                    snap_s.is_in_shared_watch()
                                        && snap_s
                                            .active_watch_offer
                                            .as_ref()
                                            .is_some_and(|o| o.kind == WatchShareKind::P2pStream)
                                };
                                if is_stream_offer
                                    && joined_p2p
                                    && st.stream_store.is_active()
                                    && !st.stream_mesh.is_active()
                                {
                                    let local_id = st.party_store.snapshot().local_peer_id;
                                    if let Err(err) = st.stream_mesh.start_guest(local_id) {
                                        warn!(
                                            "mod-p2p-stream: failed to auto-start receiver: {err}"
                                        );
                                    }
                                }
                                if st.stream_mesh.is_active() {
                                    st.stream_mesh.handle_signal(sig);
                                }
                            } else {
                                st.party_mesh.handle_signal(sig.clone());
                                st.voice_mesh.handle_signal(sig);
                            }
                        }
                        if let Some(cmd) = outcome.sync_cmd {
                                                    match cmd {
                                                        SyncCommand::StreamUrl { url, title, .. } => {
                                                            if !is_safe_http_url(&url) {
                                                                warn!(url = %url, "Syncplay: rejected unsafe StreamUrl scheme");
                                                                continue;
                                                            }
                                                            info!(url = %url, title = %title, "Syncplay: auto-opening room stream URL");
                                                            match web_bridge::classify_url(&url) {
                                                                Some(UrlRoute::DirectMedia(clean)) => {
                                                                    let _ = open_direct_stream(&ui, &st, &clean, false);
                                                                }
                                                                Some(UrlRoute::WebSite(clean)) => {
                                                                    web_bridge::open_web_url(&ui, &st, &clean, false);
                                                                }
                                                                None => {}
                                                            }
                                                        }
                                                        SyncCommand::WebUrl { url } => {
                                                            if !is_safe_http_url(&url) {
                                                                warn!(url = %url, "Syncplay: rejected unsafe WebUrl scheme");
                                                                continue;
                                                            }
                                                            info!(url = %url, "Syncplay: auto-opening room web URL");
                                                            web_bridge::open_web_url(&ui, &st, &url, false);
                                                        }
                                other => {
                                    if web_bridge::apply_remote_sync_to_web(
                                        &ui,
                                        &st,
                                        &other,
                                        outcome.sync_sender_one_way_sec,
                                    ) {
                                        continue;
                                    }
                                    let watching_live_p2p = st.stream_mesh.is_active()
                                        && st.stream_mesh.role() == MeshRole::Guest;
                                    if !watching_live_p2p
                                        || matches!(other, SyncCommand::MediaChanged { .. })
                                    {
                                        apply_sync_command(
                                            &ui,
                                            &st,
                                            other,
                                            outcome.sync_sender_one_way_sec,
                                            &mut sync_speed,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => warn!("mod-party: rejected incoming envelope: {err}"),
                }
            }

            // Резервный WSS-пинг (только если не ко всем пирам открыт P2P) + таймаут 25 с
            let snap_now = st.party_store.snapshot();
            if snap_now.in_room && last_rtt_ping.elapsed() >= Duration::from_millis(1500) {
                last_rtt_ping = Instant::now();
                let remotes: Vec<String> = snap_now
                    .peers
                    .iter()
                    .filter(|p| p.peer_id != snap_now.local_peer_id)
                    .map(|p| p.peer_id.clone())
                    .collect();
                if !remotes.is_empty() {
                    if !st.party_mesh.all_peers_open(&remotes) {
                        if let Ok(ping_env) = st.party_store.send_ping() {
                            let _ = st.party_transport.publish(&ping_env);
                        }
                    }
                    let pruned = st.party_store.prune_stale_peers(DEFAULT_PEER_TIMEOUT_MS);
                    if !pruned.removed_peer_ids.is_empty() {
                        party_ui_dirty = true;
                        peers_sync_needed = true;
                        if pruned.watch_session_ended.is_some() {
                                                    if st.stream_mesh.is_active()
                                                        && st.stream_mesh.role() == MeshRole::Guest
                                                    {
                                                        stop_p2p_stream(&ui, &st, false);
                                                    }
                                                    if (sync_speed - 1.0).abs() > 0.001
                                                        || (current_playback_rate(&ui) - 1.0).abs() > 0.001
                                                    {
                                                        let _ = st
                                                            .player
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner())
                                                            .set_speed(1.0);
                                                        sync_speed = 1.0;
                                                        sync_speed_across_windows(&ui, &st, 1.0);
                                                    }
                                                }
                        if pruned.host_timed_out {
                            ui.set_status_text(
                                tr(
                                    en,
                                    "Lost connection to host (timeout)",
                                    "Связь с хостом потеряна (таймаут)",
                                )
                                .into(),
                            );
                        }
                    }
                }
            }

            // Кик из комнаты или обновление списка пиров для мешей
            if party_ui_dirty
                && !st.party_store.snapshot().in_room
                && st.party_transport.status().active
            {
                if st.voice_mesh.is_active() {
                    st.voice_mesh.stop();
                    st.voice_store.stop_audio();
                    sync_voice_ui(&ui, &st);
                }
                if st.party_mesh.is_active() {
                    st.party_mesh.stop();
                }
                stop_p2p_stream(&ui, &st, false);
                st.party_transport.disconnect();
                restore_own_ice_servers(&st);
                if (sync_speed - 1.0).abs() > 0.001
                                    || (current_playback_rate(&ui) - 1.0).abs() > 0.001
                                {
                                    let _ = st
                                        .player
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .set_speed(1.0);
                                    sync_speed = 1.0;
                                    sync_speed_across_windows(&ui, &st, 1.0);
                                }
                ui.set_status_text(
                    tr(
                        en,
                        "Host kicked you from the room",
                        "Хост исключил вас из комнаты",
                    )
                    .into(),
                );
            } else if peers_sync_needed || party_ui_dirty {
                let peer_ids = remote_peer_ids(&st.party_store);
                if st.party_mesh.is_active() {
                    st.party_mesh.sync_peers(peer_ids.clone());
                }
                if st.voice_mesh.is_active() {
                    st.voice_mesh.sync_peers(peer_ids);
                }
                if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                    st.stream_mesh
                        .sync_peers(p2p_viewer_peer_ids(&st.party_store));
                }
            }

            let ws_now = st.party_transport.status();
            let route_now = current_route_label(&st);
            if party_ui_dirty
                || last_wss_status.as_ref() != Some(&ws_now)
                || route_now != last_route
            {
                sync_party_ui(&ui, &st);
                last_wss_status = Some(ws_now);
                last_route = route_now;
            }

            flush_party_signals(&st.party_mesh, &st.party_store, &st.party_transport);
            flush_voice_signals(&st.voice_mesh, &st.party_store, &st.party_transport);
            flush_stream_signals(&st.stream_mesh, &st.party_store, &st.party_transport);

            let events = st.stream_mesh.drain_events();
            let had_events = !events.is_empty();
            for ev in events {
                match ev {
                    StreamEvent::HostStarted { codec_label } => {
                        ui.set_p2p_codec_label(codec_label.into());
                    }
                    StreamEvent::GuestStreamReady {
                        title,
                        codec_label,
                        duration,
                        start_sec,
                        video_url,
                        audio_url,
                        tracks,
                        multi_audio,
                    } => {
                        web_bridge::close_web_session(&ui, &st);
                        *st.active_cue.borrow_mut() = None;
                        sync_playlist_ui(&ui, &st);
                        st.audio_assets.borrow_mut().cancel_current();
                        st.scrub_preview.borrow_mut().clear();
                        ui.set_is_audio_mode(false);
                        ui.set_has_waveform(false);
                        ui.set_has_audio_cover(false);
                        ui.set_has_scrub_preview(false);

                        let first_tid = tracks.first().map(|t| t.id).unwrap_or(0);
                                                let safe_dur = if duration.is_finite() {
                                                    duration.max(0.0)
                                                } else {
                                                    0.0
                                                };
                                                let raw_start = if start_sec.is_finite() {
                                                    start_sec.max(0.0)
                                                } else {
                                                    0.0
                                                };
                                                let safe_start = if safe_dur > 0.0 {
                                                    raw_start.min(safe_dur)
                                                } else {
                                                    raw_start
                                                };
                                                {
                                                    let mut sess = st.guest_stream_session.borrow_mut();
                                                    sess.title = title.clone();
                                                    sess.codec_label = codec_label.clone();
                                                    sess.duration = safe_dur;
                                                    sess.base_start_sec = safe_start;
                                                    sess.mpv_pos_origin = None;
                                                    sess.video_url = video_url.clone();
                                                    sess.audio_url = audio_url.clone();
                                                    sess.multi_audio = multi_audio;
                                                    sess.tracks = tracks.clone();
                                                    sess.selected_track_id = first_tid;
                                                    sess.reload_gen = sess.reload_gen.wrapping_add(1);
                                                }
                                                if multi_audio {
                                                    st.audio_model.set_vec(
                                                        tracks
                                                            .iter()
                                                            .map(|t| TrackItem {
                                                                id: t.id as i32,
                                                                label: t.label.clone().into(),
                                                                selected: t.id == first_tid,
                                                            })
                                                            .collect::<Vec<_>>(),
                                                    );
                                                }
                                                let open_res = st
                                                    .player
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .open_p2p_stream(&video_url, audio_url.as_deref(), &title);
                                                match open_res {
                                                    Ok(()) => {
                                                        reset_ab_loop_if_active(&ui);
                                                        st.current_path.borrow_mut().clear();
                                *st.last_direct_stream_url.borrow_mut() = None;
                                let now = Instant::now();
                                st.last_top_activity.set(now);
                                st.last_dock_activity.set(now);
                                ui.set_top_osd_visible(true);
                                ui.set_dock_osd_visible(true);
                                ui.set_media_title(format!("P2P: {title}").into());
                                ui.set_has_video(true);
                                ui.set_is_stopped(false);
                                ui.set_is_playing(true);
                                ui.set_position(safe_start as f32);
                                ui.set_duration(safe_dur as f32);
                                ui.set_pos_text(format_time(safe_start).into());
                                ui.set_dur_text(format_time(safe_dur).into());
                                ui.set_skip_op_visible(false);
                                ui.set_active_nav(0);
                                let msg = if en {
                                    format!(
                                        "P2P stream: {codec_label}{}",
                                        if multi_audio { " • multi-audio" } else { "" }
                                    )
                                } else {
                                    format!(
                                        "P2P-стрим: {codec_label}{}",
                                        if multi_audio {
                                            " • мульти-озвучка"
                                        } else {
                                            ""
                                        }
                                    )
                                };
                                ui.set_status_text(msg.into());
                                ui.window().request_redraw();
                            }
                            Err(err) => {
                                error!("Failed to open P2P stream: {err}");
                                let msg = if en {
                                    format!("P2P player error: {err}")
                                } else {
                                    format!("Ошибка P2P-плеера: {err}")
                                };
                                ui.set_status_text(msg.into());
                            }
                        }
                    }
                    StreamEvent::GuestStreamReset { start_sec } => {
                                            let (v_url, a_url, title, safe_start, dur) = {
                                                let mut sess = st.guest_stream_session.borrow_mut();
                                                let dur = sess.duration;
                                                let raw_start = if start_sec.is_finite() {
                                                    start_sec.max(0.0)
                                                } else {
                                                    0.0
                                                };
                                                let safe_start = if dur > 0.0 {
                                                    raw_start.min(dur)
                                                } else {
                                                    raw_start
                                                };
                                                sess.base_start_sec = safe_start;
                                                sess.mpv_pos_origin = None;
                                                sess.reload_gen = sess.reload_gen.wrapping_add(1);
                                                let g = sess.reload_gen;
                                                let tid = sess.selected_track_id;
                                                let v = format!("{}?g={g}", sess.video_url);
                                                let a = sess
                                                    .audio_url
                                                    .as_ref()
                                                    .map(|u| format!("{u}?t={tid}&g={g}"));
                                                (v, a, sess.title.clone(), safe_start, dur)
                                            };
                                            if !title.is_empty() {
                                                let _ = st
                                                    .player
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .open_p2p_stream(&v_url, a_url.as_deref(), &title);
                            ui.set_position(safe_start as f32);
                            ui.set_pos_text(format_time(safe_start).into());
                            if dur > 0.0 {
                                ui.set_duration(dur as f32);
                                ui.set_dur_text(format_time(dur).into());
                            }
                            let msg = if en {
                                format!("P2P stream: seek to {}", format_time(safe_start))
                            } else {
                                format!("P2P-стрим: переход на {}", format_time(safe_start))
                            };
                            ui.set_status_text(msg.into());
                        }
                    }
                    StreamEvent::GuestPaused { paused } => {
                        if let Ok(mut p) = st.player.try_lock() {
                            let _ = p.set_paused(paused);
                        }
                        ui.set_is_playing(!paused);
                        ui.set_status_text(if paused {
                            tr(en, "P2P stream: Paused (host)", "P2P-стрим: Пауза (хост)").into()
                        } else {
                            tr(en, "P2P stream: Playing", "P2P-стрим: Воспроизведение").into()
                        });
                    }
                    StreamEvent::Stopped { reason } => {
                        if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
                            stop_p2p_stream(&ui, &st, false);
                        } else {
                            let was_multi = st.guest_stream_session.borrow().multi_audio;
                            *st.guest_stream_session.borrow_mut() = GuestStreamSession::default();
                            if was_multi {
                                st.audio_model.set_vec(Vec::new());
                            }
                        }
                        ui.set_status_text(reason.into());
                    }
                }
            }

            let p2p_key = (
                st.stream_store.is_active(),
                st.stream_mesh.is_active(),
                st.stream_mesh.role() == MeshRole::Host,
                st.stream_mesh.connected_peers(),
            );
            if had_events || p2p_key != last_p2p_key {
                last_p2p_key = p2p_key;
                sync_p2p_ui(&ui, &st);
            }

            let snap = st.voice_store.snapshot();
            let in_call = st.voice_mesh.is_active();
            ui.set_voice_in_call(in_call);
            ui.set_voice_peers(st.voice_mesh.connected_peers() as i32);

            if snap.active {
                was_voice_active = true;
                ui.set_voice_mic_level(snap.mic_level);
                ui.set_voice_speaking(snap.speaking || snap.remote_speaking);
            } else if was_voice_active {
                was_voice_active = false;
                ui.set_voice_mic_level(0.0);
                ui.set_voice_speaking(false);
            }

            let trigger_duck = if snap.loopback {
                snap.active && snap.speaking
            } else {
                snap.active && snap.remote_speaking
            };

            let cur_mult = st.ducking_mult.get();
            let next_mult = step_ducking_multiplier(trigger_duck, cur_mult, &snap.dsp);
            if (next_mult - cur_mult).abs() > 0.005 {
                st.ducking_mult.set(next_mult);
                if let Ok(mut p) = st.player.try_lock() {
                    let effective = (st.user_volume.get() * next_mult) as f64;
                    let _ = p.set_volume(effective);
                }
            }
            web_bridge::apply_web_ducking(&st, next_mult);
        });
    }

    // 3. Плавный 60 FPS таймер полосы прогресса (работает строго при видимом доке и активном Play)
    let playhead = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let smoother = Rc::clone(&smoother);

        playhead.start(
            TimerMode::Repeated,
            Duration::from_millis(PLAYHEAD_TICK_MS),
            move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                if !ui.get_has_video() || ui.get_is_stopped() || !ui.get_is_playing() {
                    return;
                }
                if ui.window().is_minimized() {
                    return;
                }
                let active_nav = ui.get_active_nav();
                if ui.get_web_active() && active_nav == 0 {
                    return;
                }
                let video_canvas = active_nav == 0 && !ui.get_is_audio_mode();
                let dock_visible = !video_canvas
                    || ui.get_dock_osd_visible()
                    || ui.get_right_drawer_open()
                    || ui.get_signal_path_open()
                    || ui.global::<PluginsState>().get_pill_menu_open();
                if !dock_visible {
                    return;
                }

                let now = Instant::now();
                let speed = ui.global::<ControlState>().get_playback_speed() as f64;
                let stepped = {
                    let mut sm = smoother.borrow_mut();
                    sm.sync_external_jump(ui.get_position(), now);
                    sm.step(speed, now).map(|pos| {
                        sm.mark_ui_pos(pos as f32);
                        (pos, sm.take_changed_sec(pos))
                    })
                };

                if let Some((pos, changed_sec)) = stepped {
                    ui.set_position(pos as f32);
                    if changed_sec.is_some() {
                        ui.set_pos_text(format_time(pos).into());
                    }
                }
            },
        );
    }

    AppTimers {
        metrics,
        p2p_voice,
        playhead,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playhead_smoother_glides_without_backward_jitter_and_snaps_on_seek() {
        let mut sm = PlayheadSmoother::new();
        let t0 = Instant::now();
        let key = ("track.flac".to_string(), None);

        let p0 = sm.sync_anchor(10.0, 120.0, true, key.clone(), t0);
        assert!((p0 - 10.0).abs() < 1e-6);

        // Шаг вперёд на 50 мс — полоска плавно ушла на 10.05
        let t1 = t0 + Duration::from_millis(50);
        let p1 = sm.step(1.0, t1).expect("step");
        assert!((p1 - 10.05).abs() < 1e-6);

        // Опорный mpv отстал на 20 мс (джиттер буфера) — назад не прыгаем, мягко притормаживаем
        let p_anchor = sm.sync_anchor(10.03, 120.0, true, key.clone(), t1);
        assert!((p_anchor - 10.05).abs() < 1e-6);
        assert!(sm.rate_corr < 1.0);

        // Резкий seek на 60.0 — мгновенный снап без инерции
        let t2 = t1 + Duration::from_millis(20);
        sm.mark_ui_pos(p_anchor as f32);
        sm.sync_external_jump(60.0, t2);
        assert!((sm.current_pos - 60.0).abs() < 1e-4);
        assert!((sm.rate_corr - 1.0).abs() < 1e-6);
    }

    #[test]
    fn auto_advance_handles_instant_eof_manual_pause_and_fast_eof_limit() {
        let mut guard = AutoAdvanceGuard::new();
        let t0 = Instant::now();

        // Мгновенный EOF (например, пустой прегэп HTOA) переключает один раз на эпоху загрузки
        assert_eq!(
            guard.poll(true, true, true, 1, false, false, false, t0),
            AutoAdvanceDecision::Advance
        );
        assert_eq!(
            guard.poll(
                true,
                true,
                true,
                1,
                false,
                false,
                false,
                t0 + Duration::from_millis(200)
            ),
            AutoAdvanceDecision::None
        );

        // Перемотка назад сбрасывает handled_epoch для повторного срабатывания
        assert_eq!(
            guard.poll(
                true,
                false,
                true,
                1,
                false,
                false,
                false,
                t0 + Duration::from_millis(400)
            ),
            AutoAdvanceDecision::None
        );
        assert_eq!(
            guard.poll(
                true,
                true,
                true,
                1,
                false,
                false,
                false,
                t0 + Duration::from_millis(2000)
            ),
            AutoAdvanceDecision::Advance
        );

        // Ручная пауза, повтор одного трека и замок гостя блокируют автопереход
        assert_eq!(
            guard.poll(
                true,
                true,
                false,
                2,
                true,
                false,
                false,
                t0 + Duration::from_secs(5)
            ),
            AutoAdvanceDecision::None
        );
        assert_eq!(
            guard.poll(
                true,
                true,
                true,
                3,
                true,
                true,
                false,
                t0 + Duration::from_secs(5)
            ),
            AutoAdvanceDecision::None
        );
        assert_eq!(
            guard.poll(
                true,
                true,
                true,
                4,
                true,
                false,
                true,
                t0 + Duration::from_secs(5)
            ),
            AutoAdvanceDecision::None
        );

        // Повторный pos_fallback без eof_reached на той же эпохе не должен триггерить второй Advance
        assert_eq!(
            guard.poll(
                true,
                false,
                true,
                5,
                true,
                false,
                false,
                t0 + Duration::from_secs(10)
            ),
            AutoAdvanceDecision::Advance
        );
        assert_eq!(
            guard.poll(
                true,
                false,
                true,
                5,
                true,
                false,
                false,
                t0 + Duration::from_secs(10) + Duration::from_millis(200)
            ),
            AutoAdvanceDecision::None
        );

        // Цепочка подряд мгновенных EOF обрывается после MAX_FAST_EOF_STREAK переходов
        guard.reset();
        let base = t0 + Duration::from_secs(20);
        for i in 0..MAX_FAST_EOF_STREAK {
            assert_eq!(
                guard.poll(
                    true,
                    true,
                    true,
                    10 + i as u64,
                    false,
                    false,
                    false,
                    base + Duration::from_millis(200 * i as u64)
                ),
                AutoAdvanceDecision::Advance
            );
        }
        assert_eq!(
            guard.poll(
                true,
                true,
                true,
                100,
                false,
                false,
                false,
                base + Duration::from_millis(200 * MAX_FAST_EOF_STREAK as u64)
            ),
            AutoAdvanceDecision::LimitReached
        );
    }

    #[test]
    fn status_autoclear_expires_toasts_and_keeps_errors_longer() {
        let mut ac = StatusAutoClear::new();
        let t0 = Instant::now();

        // Обычный тост держится 3с и откатывается к дефолту
        assert_eq!(ac.poll("Акцент: Кримсон", "Artist", t0), None);
        assert_eq!(
            ac.poll(
                "Акцент: Кримсон",
                "Artist",
                t0 + Duration::from_millis(2900)
            ),
            None
        );
        assert_eq!(
            ac.poll(
                "Акцент: Кримсон",
                "Artist",
                t0 + Duration::from_millis(3000)
            ),
            Some("Artist".to_string())
        );

        // Повторный показ того же текста заводит таймер заново
        assert_eq!(
            ac.poll(
                "Акцент: Кримсон",
                "Artist",
                t0 + Duration::from_millis(3200)
            ),
            None
        );

        // Ошибки живут до 4.5с
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(ac.poll("Ошибка: нет файла", "Остановлено", t1), None);
        assert_eq!(
            ac.poll(
                "Ошибка: нет файла",
                "Остановлено",
                t1 + Duration::from_millis(3500)
            ),
            None
        );
        assert_eq!(
            ac.poll(
                "Ошибка: нет файла",
                "Остановлено",
                t1 + Duration::from_millis(4500)
            ),
            Some("Остановлено".to_string())
        );

        // Совпадение с дефолтным статусом не сбрасывается
        assert_eq!(
            ac.poll("Остановлено", "Остановлено", t1 + Duration::from_secs(6)),
            None
        );
    }
}
