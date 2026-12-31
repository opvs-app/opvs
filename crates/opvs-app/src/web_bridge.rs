use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use mod_party::SyncCommand;
use mod_web::{normalize_web_url, urls_match, WebBounds, WebEvent, WebHotkey, WebVideoAction};
use opvs_core::config::normalize_bookmark_key;
use opvs_core::OpvsEvent;
use opvs_ui::{MainWindow, PluginsState, Theme};
use slint::ComponentHandle;
use tracing::{error, info, warn};

use crate::{format_time, runtime, win_drop, AppState};

const TOP_BAR_LOGICAL_H: f32 = 56.0;
const TASK_BAR_LOGICAL_H: f32 = 34.0;
const MIN_WEB_WIDTH_PX: i32 = 120;
const MIN_WEB_HEIGHT_PX: i32 = 90;
const REMOTE_ECHO_SUPPRESS_MS: u64 = 1500;
const PENDING_SYNC_TTL_SECS: u64 = 15;
const PENDING_APPLY_SUPPRESS_MS: u64 = 1500;
const PENDING_UNLOAD_GRACE_MS: u64 = 1200;

const DIRECT_MEDIA_EXTS: &[&str] = &[
    ".m3u8", ".mpd", ".mp4", ".webm", ".mkv", ".mov", ".ts", ".mp3", ".flac", ".ogg", ".opus",
    ".wav", ".m4a", ".aac",
];

/// Дедупликатор событий `web_video_meta` по `(url, player_host)`, чтобы не гонять
/// одинаковый JSON в Luau-плагины каждые 2.5с во время воспроизведения одного iframe-плеера.
#[derive(Default)]
struct WebVideoMetaDedup {
    last: Option<(String, String)>,
}

impl WebVideoMetaDedup {
    fn should_emit(&mut self, url: &str, player_host: &str) -> bool {
        if url.is_empty() || player_host.is_empty() {
            return false;
        }
        if self
            .last
            .as_ref()
            .is_some_and(|(u, h)| u == url && h == player_host)
        {
            return false;
        }
        self.last = Some((url.to_string(), player_host.to_string()));
        true
    }

    fn on_url_changed(&mut self, url: &str) {
        if self.last.as_ref().is_some_and(|(u, _)| u != url) {
            self.last = None;
        }
    }

    fn clear(&mut self) {
        self.last = None;
    }
}

thread_local! {
    static WEB_VIDEO_META_DEDUP: RefCell<WebVideoMetaDedup> =
        const { RefCell::new(WebVideoMetaDedup { last: None }) };
    static WEB_FS_WAS_MAXIMIZED: Cell<bool> = const { Cell::new(false) };
}

type ResolvedWebSync = (Option<f64>, Option<(WebVideoAction, f64)>);

/// Буфер отложенной синхронизации: взводится только на время загрузки нового URL по команде комнаты.
#[derive(Debug, Clone)]
pub(crate) struct PendingWebSync {
    playback: Option<(WebVideoAction, f64, Instant)>,
    rate: Option<f64>,
    created_at: Instant,
    expires_at: Instant,
}

impl PendingWebSync {
    fn arm(slot: &mut Option<Self>, now: Instant) {
        *slot = Some(Self {
            playback: None,
            rate: None,
            created_at: now,
            expires_at: now + Duration::from_secs(PENDING_SYNC_TTL_SECS),
        });
    }

    fn record(&mut self, action: WebVideoAction, value: f64, now: Instant) {
        if !value.is_finite() {
            return;
        }
        self.expires_at = now + Duration::from_secs(PENDING_SYNC_TTL_SECS);
        match action {
            WebVideoAction::Rate => self.rate = Some(value.clamp(0.25, 4.0)),
            other => self.playback = Some((other, value.max(0.0), now)),
        }
    }

    fn has_commands(&self) -> bool {
        self.playback.is_some() || self.rate.is_some()
    }

    fn is_expired(&self, now: Instant) -> bool {
        now > self.expires_at
    }

    /// Не даёт прощальному `Pause` уходящей страницы съесть буфер до прихода `VideoGrabbed` с новой.
    fn can_flush_on_video_event(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at)
            >= Duration::from_millis(PENDING_UNLOAD_GRACE_MS)
    }

    /// Возвращает актуальные `(rate, (action, target_sec))` с учётом времени загрузки страницы для `Play`.
    fn resolve(&self, now: Instant) -> Option<ResolvedWebSync> {
        if self.is_expired(now) {
            return None;
        }
        let eff_rate = self
            .rate
            .filter(|r| r.is_finite() && (0.25..=4.0).contains(r))
            .unwrap_or(1.0);
        let playback = self.playback.map(|(action, pos, received_at)| {
            let target = match action {
                WebVideoAction::Play => {
                    let elapsed = now.saturating_duration_since(received_at).as_secs_f64();
                    (pos + elapsed * eff_rate).max(0.0)
                }
                _ => pos.max(0.0),
            };
            (action, target)
        });
        Some((self.rate, playback))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UrlRoute {
    DirectMedia(String),
    WebSite(String),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WebLayoutInput {
    pub(crate) win_width_px: u32,
    pub(crate) win_height_px: u32,
    pub(crate) scale_factor: f32,
    pub(crate) ui_scale: f32,
    pub(crate) active_nav: i32,
    pub(crate) is_mini: bool,
    pub(crate) is_fullscreen: bool,
    pub(crate) web_fullscreen: bool,
    pub(crate) plugin_task_visible: bool,
    pub(crate) party_invite_visible: bool,
}

fn extract_host_and_path(url: &str) -> (&str, &str) {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let (authority, path_q) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("");
    let path = path_q.split(['?', '#']).next().unwrap_or("");
    (host, path)
}

/// Разводит ссылки: прямые медиафайлы и потоки (`.m3u8`/`.mp4`/`.mkv`/`.flac`) идут в `libmpv`,
/// а весь веб (YouTube, Twitch, Netflix, Spotify, кино/аниме-сайты) — во встроенный `mod-web`.
pub(crate) fn classify_url(raw: &str) -> Option<UrlRoute> {
    let url = normalize_web_url(raw)?;
    let (_, path_raw) = extract_host_and_path(&url);
    let path = path_raw.to_ascii_lowercase();

    if DIRECT_MEDIA_EXTS.iter().any(|ext| path.ends_with(ext)) {
        Some(UrlRoute::DirectMedia(url))
    } else {
        Some(UrlRoute::WebSite(url))
    }
}

pub(crate) fn display_host(url: &str) -> String {
    let (host, _) = extract_host_and_path(url);
    let clean = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("WWW."))
        .unwrap_or(host);
    if clean.is_empty() {
        url.to_string()
    } else {
        clean.to_string()
    }
}

/// Считает физические координаты Layer 2 WebView2 Composition внутри окна OPVS.
/// Стеклянные шторки (`SettingsDrawer`, `RightPanel`, `ControlPanelContent`, `ChatDrawer`,
/// `RoomCard`) и `PlayerBar` рисуются в Layer 3/4 прямо поверх сайта с живым D2D1-блюром,
/// поэтому WebView2 не сжимается и не переразмещается при их анимации.
pub(crate) fn compute_web_layout(inp: WebLayoutInput) -> Option<WebBounds> {
    if inp.active_nav != 0 {
        return None;
    }
    let w = inp.win_width_px as i32;
    let h = inp.win_height_px as i32;
    if w < MIN_WEB_WIDTH_PX || h < MIN_WEB_HEIGHT_PX {
        return None;
    }

    if inp.web_fullscreen || inp.is_fullscreen {
        return Some(WebBounds {
            x: 0,
            y: 0,
            width: w,
            height: h,
        });
    }

    let scale = if inp.scale_factor.is_finite() && inp.scale_factor > 0.25 {
        inp.scale_factor
    } else {
        1.0
    };
    let ui_scale = if inp.ui_scale.is_finite() && inp.ui_scale > 0.25 {
        inp.ui_scale
    } else {
        1.0
    };

    let show_top_strip = (inp.plugin_task_visible || inp.party_invite_visible) && !inp.is_mini;
    let top_log = TOP_BAR_LOGICAL_H
        + if show_top_strip {
            TASK_BAR_LOGICAL_H
        } else {
            0.0
        };
    let top_px = (top_log * ui_scale * scale).round() as i32;
    let height = h - top_px;
    if height < MIN_WEB_HEIGHT_PX {
        return None;
    }

    Some(WebBounds {
        x: 0,
        y: top_px,
        width: w,
        height,
    })
}

fn current_layout_input(ui: &MainWindow, web_fullscreen: bool) -> WebLayoutInput {
    let win = ui.window();
    let size = win.size();
    WebLayoutInput {
        win_width_px: size.width,
        win_height_px: size.height,
        scale_factor: win.scale_factor(),
        ui_scale: ui.global::<Theme>().get_ui_scale(),
        active_nav: ui.get_active_nav(),
        is_mini: ui.get_is_mini(),
        is_fullscreen: ui.get_is_fullscreen(),
        web_fullscreen,
        plugin_task_visible: ui.get_plugin_task_visible(),
        party_invite_visible: ui.get_party_invite_visible(),
    }
}

/// Возвращает актуальные границы активного WebView2 для маршрутизации ввода (`WebInputRouter`).
pub(crate) fn current_web_bounds(ui: &MainWindow, st: &AppState) -> Option<WebBounds> {
    if !ui.get_web_active() || ui.get_active_nav() != 0 {
        return None;
    }
    let snap = st.web_store.snapshot();
    snap.active_url.as_ref()?;
    compute_web_layout(current_layout_input(ui, snap.fullscreen))
}

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

pub(crate) fn open_web_url(
    ui: &MainWindow,
    st: &AppState,
    raw_url: &str,
    broadcast_to_party: bool,
) {
    let en = is_en(st);
    if !st.web_store.is_active() {
        ui.set_status_text(
            if en {
                "mod-web is disabled (enable in Settings -> Modules)"
            } else {
                "Модуль mod-web выключен (включи в Настройках -> Модули)"
            }
            .into(),
        );
        return;
    }
    let Some(url) = normalize_web_url(raw_url) else {
        ui.set_status_text(
            if en {
                "Invalid web URL"
            } else {
                "Некорректная веб-ссылка"
            }
            .into(),
        );
        return;
    };

    // Если команда пришла от комнаты и у нас уже открыт этот же URL — не перезагружаем страницу
    if !broadcast_to_party && st.web_host.is_loaded() {
        if let Some(cur) = st.web_store.current_url() {
            if urls_match(&cur, &url) {
                *st.web_pending_sync.borrow_mut() = None;
                ui.set_active_nav(0);
                ui.set_web_active(true);
                return;
            }
        }
    }

    WEB_VIDEO_META_DEDUP.with(|d| d.borrow_mut().clear());

    if broadcast_to_party {
        *st.web_pending_sync.borrow_mut() = None;
    } else {
        // Взводим буфер ожидания только на время реальной навигации по команде комнаты
        PendingWebSync::arm(&mut st.web_pending_sync.borrow_mut(), Instant::now());
        // Глушим возможную паузу уходящей страницы и автоплей 0:00 на новой
        st.web_suppress_until
            .set(Instant::now() + Duration::from_millis(PENDING_APPLY_SUPPRESS_MS));
    }

    runtime::stop_p2p_stream(ui, st, true);

    {
        let mut p = st.player.lock().unwrap_or_else(|e| e.into_inner());
        if ui.get_has_video() && !ui.get_is_stopped() && st.active_cue.borrow().is_none() {
            let cur = st.current_path.borrow().clone();
            if !cur.is_empty() && st.library_store.is_active() {
                let m = p.metrics();
                if m.duration > 1.0 {
                    st.library_store
                        .update_progress(&cur, m.position, m.duration);
                }
            }
        }
        p.unload_mpv();
    }
    *st.active_cue.borrow_mut() = None;
    *st.last_direct_stream_url.borrow_mut() = None;
    st.audio_assets.borrow_mut().cancel_current();
    st.current_audio_bit_depth.set(None);
    st.scrub_preview.borrow_mut().clear();
    if ui.get_has_video() {
        ui.set_has_video(false);
        ui.set_is_audio_mode(false);
        ui.set_is_playing(false);
        ui.set_is_stopped(false);
        ui.set_skip_op_visible(false);
        ui.set_has_scrub_preview(false);
    }
    st.current_path.borrow_mut().clear();
    ui.global::<PluginsState>().set_pill_menu_open(false);
    st.bus.publish(OpvsEvent::MediaChanged {
        title: String::new(),
        uri: String::new(),
        duration: 0.0,
        is_audio: false,
    });

    ui.set_active_nav(0);
    ui.set_omnibox_open(false);
    ui.set_room_card_open(false);
    if ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 0 {
        ui.set_right_drawer_open(false);
    }
    ui.set_signal_path_open(false);
    ui.set_top_osd_visible(true);

    let hwnd = win_drop::main_hwnd();
    let layout = compute_web_layout(current_layout_input(ui, false));
    let initially_visible = layout.is_some();
    let bounds = layout.unwrap_or_else(|| {
        let sz = ui.window().size();
        let show_strip =
            (ui.get_plugin_task_visible() || ui.get_party_invite_visible()) && !ui.get_is_mini();
        let top_log = TOP_BAR_LOGICAL_H + if show_strip { TASK_BAR_LOGICAL_H } else { 0.0 };
        let top_px = (top_log * ui.global::<Theme>().get_ui_scale() * ui.window().scale_factor())
            .round() as i32;
        WebBounds {
            x: 0,
            y: top_px,
            width: (sz.width as i32).max(MIN_WEB_WIDTH_PX),
            height: ((sz.height as i32) - top_px).max(MIN_WEB_HEIGHT_PX),
        }
    });

    #[cfg(windows)]
    let open_res = st.web_host.open_url_composition(
        hwnd,
        crate::platform_win::web_visual(),
        &url,
        bounds,
        initially_visible,
    );
    #[cfg(not(windows))]
    let open_res = st.web_host.open_url(hwnd, &url, bounds, initially_visible);

    match open_res {
        Ok(()) => {
            ui.set_web_active(true);
            let host = display_host(&url);
            ui.set_media_title(format!("WEB: {host}").into());
            let msg = if en {
                format!("Web player: {host} (AdBlock active)")
            } else {
                format!("Веб-плеер: {host} (AdBlock активен)")
            };
            ui.set_status_text(msg.into());
            info!(url = %url, "mod-web: opened embedded website");
            if broadcast_to_party {
                runtime::broadcast_sync(st, SyncCommand::WebUrl { url });
            }
        }
        Err(err) => {
            *st.web_pending_sync.borrow_mut() = None;
            error!("mod-web: failed to open website: {err}");
            let msg = if en {
                format!("Web player error: {err}")
            } else {
                format!("Ошибка веб-плеера: {err}")
            };
            ui.set_status_text(msg.into());
        }
    }
}

pub(crate) fn close_web_session(ui: &MainWindow, st: &AppState) {
    *st.web_pending_sync.borrow_mut() = None;
    WEB_VIDEO_META_DEDUP.with(|d| d.borrow_mut().clear());
    let snap = st.web_store.snapshot();
    if !st.web_host.is_loaded() && snap.active_url.is_none() {
        return;
    }
    if snap.fullscreen && ui.window().is_fullscreen() {
        ui.window().set_fullscreen(false);
        ui.set_is_fullscreen(false);
        if WEB_FS_WAS_MAXIMIZED.with(|c| c.replace(false)) {
            ui.window().set_maximized(true);
            ui.set_is_maximized(true);
        }
        win_drop::ensure_main_window_frame();
    }
    st.web_host.close_page();
    ui.set_web_active(false);
    ui.set_web_bookmarked(false);
    if !ui.get_has_video() {
        st.bus.publish(OpvsEvent::MediaChanged {
            title: String::new(),
            uri: String::new(),
            duration: 0.0,
            is_audio: false,
        });
    }
    info!("mod-web: embedded web session closed and WebView2 unloaded");
}

/// Кнопка в веб-тулбаре: в `Solo` делится сайтом с комнатой (`WatchOffer`),
/// в `Shared` выравнивает URL и таймкод всех участников общего просмотра.
pub(crate) fn sync_web_to_party(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let snap = st.party_store.snapshot();
    if snap.in_room && !snap.is_in_shared_watch() {
        runtime::share_current_watch(ui, st);
        return;
    }
    if runtime::is_guest_locked(&st.party_store) {
        ui.set_status_text(
            if en {
                "Web player controls are locked by host"
            } else {
                "Управление веб-плеером заблокировано хостом"
            }
            .into(),
        );
        return;
    }
    *st.web_pending_sync.borrow_mut() = None;
    let url_opt = st.web_store.current_url();
    if snap.is_in_shared_watch() {
        if let Some(url) = url_opt {
            runtime::broadcast_sync(st, SyncCommand::WebUrl { url });
        }
    }
    let requested = st.web_host.request_sync_state();
    if snap.is_in_shared_watch() {
        let msg = if requested {
            if en {
                "Sync: URL and timestamp sent to room"
            } else {
                "Синхронизация: URL и таймкод отправлены комнате"
            }
        } else if en {
            "Sync: URL sent to room"
        } else {
            "Синхронизация: URL отправлен комнате"
        };
        ui.set_status_text(msg.into());
    } else if requested {
        ui.set_status_text(
            if en {
                "Web player state refreshed"
            } else {
                "Состояние веб-плеера обновлено"
            }
            .into(),
        );
    }
}

/// Пробрасывает множитель Audio Ducking (0.05..=1.0) в активный WebView2.
pub(crate) fn apply_web_ducking(st: &AppState, mult: f32) {
    if st.web_host.is_loaded() {
        let _ = st.web_host.set_audio_ducking(mult);
    }
}

pub(crate) fn sync_web_layout(ui: &MainWindow, st: &AppState) {
    let snap = st.web_store.snapshot();
    if snap.active_url.is_none() {
        st.web_host.set_visible(false);
        return;
    }

    match compute_web_layout(current_layout_input(ui, snap.fullscreen)) {
        Some(bounds) => {
            st.web_host.set_bounds(bounds);
            st.web_host.set_visible(true);
        }
        None => {
            st.web_host.set_visible(false);
        }
    }
}

fn flush_pending_web_sync(ui: &MainWindow, st: &AppState) -> bool {
    let en = is_en(st);
    let pending = st.web_pending_sync.borrow_mut().take();
    let Some(pending) = pending else {
        return false;
    };
    let Some((rate_opt, playback_opt)) = pending.resolve(Instant::now()) else {
        return false;
    };
    if rate_opt.is_none() && playback_opt.is_none() {
        return false;
    }

    st.web_suppress_until
        .set(Instant::now() + Duration::from_millis(PENDING_APPLY_SUPPRESS_MS));

    if let Some(rate) = rate_opt {
        let _ = st.web_host.apply_video_cmd(WebVideoAction::Rate, rate);
    }
    if let Some((action, target)) = playback_opt {
        if !st.web_host.apply_video_cmd(action, target) {
            warn!("mod-web: failed to apply pending sync command {action:?}");
        }
        let label = match action {
            WebVideoAction::Play => {
                if en {
                    format!("Web sync: Play ({})", format_time(target))
                } else {
                    format!("Веб-синхра: Старт ({})", format_time(target))
                }
            }
            WebVideoAction::Pause => {
                if en {
                    format!("Web sync: Pause ({})", format_time(target))
                } else {
                    format!("Веб-синхра: Пауза ({})", format_time(target))
                }
            }
            WebVideoAction::Seek => {
                if en {
                    format!("Web sync: seek to {}", format_time(target))
                } else {
                    format!("Веб-синхра: переход на {}", format_time(target))
                }
            }
            WebVideoAction::Rate => {
                if en {
                    format!("Web sync: speed {target:.2}x")
                } else {
                    format!("Веб-синхра: скорость {target:.2}x")
                }
            }
        };
        ui.set_status_text(label.into());
    }
    true
}

pub(crate) fn poll_web_events(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    // Сбрасываем протухший буфер ожидания, чтобы он не подавлял ручные действия пользователя
    {
        let mut slot = st.web_pending_sync.borrow_mut();
        if slot.as_ref().is_some_and(|p| p.is_expired(Instant::now())) {
            *slot = None;
        }
    }

    let events = st.web_store.drain_events();
    if events.is_empty() {
        return;
    }

    for ev in events {
        match ev {
            WebEvent::UrlChanged { url, title } => {
                WEB_VIDEO_META_DEDUP.with(|d| d.borrow_mut().on_url_changed(&url));
                st.plugin_manager.emit_custom_event(
                    "web_url_changed",
                    serde_json::json!({
                        "url": url,
                        "title": title,
                    }),
                );
                let host = display_host(&url);
                let hosted_title = if !title.is_empty() {
                    ui.set_media_title(title.clone().into());
                    Some(title)
                } else {
                    ui.set_media_title(format!("WEB: {host}").into());
                    Some(host)
                };
                st.party_store.update_hosted_offer(
                    hosted_title,
                    Some(url.clone()),
                    None,
                    None,
                    None,
                );
                let wl = st.web_store.adblock().is_host_whitelisted(&url);
                ui.set_web_whitelisted(wl);
                let bm_key = normalize_bookmark_key(&url);
                let is_bm = st
                    .web_bookmarks
                    .borrow()
                    .iter()
                    .any(|b| normalize_bookmark_key(&b.url) == bm_key);
                ui.set_web_bookmarked(is_bm);
            }
            WebEvent::VideoGrabbed { count } => {
                if flush_pending_web_sync(ui, st) {
                    continue;
                }
                let stats = st.web_store.adblock().stats();
                let msg = if en {
                    format!(
                        "Web player captured ({count}) • AdBlock: {} blocked",
                        stats.blocked
                    )
                } else {
                    format!(
                        "Веб-плеер захвачен ({count}) • AdBlock: {} заблок.",
                        stats.blocked
                    )
                };
                ui.set_status_text(msg.into());
            }
            WebEvent::VideoEvent { action, value } => {
                if !value.is_finite() {
                    continue;
                }
                let value = match action {
                    WebVideoAction::Rate => value.clamp(0.25, 4.0),
                    _ => value.max(0.0),
                };
                // Пока взведён буфер навигации от комнаты — гасим эхо уходящей страницы и автоплей 0:00
                let pending_state = {
                    let mut slot = st.web_pending_sync.borrow_mut();
                    let now = Instant::now();
                    if let Some(p) = slot.as_ref() {
                        let ready = p.can_flush_on_video_event(now);
                        let has_cmds = p.has_commands();
                        if ready && !has_cmds {
                            *slot = None;
                            None
                        } else {
                            Some((ready, has_cmds))
                        }
                    } else {
                        None
                    }
                };
                match pending_state {
                    Some((true, true)) => {
                        let _ = flush_pending_web_sync(ui, st);
                        continue;
                    }
                    Some((false, _)) => {
                        continue;
                    }
                    _ => {}
                }
                if Instant::now() < st.web_suppress_until.get() {
                    continue;
                }
                if !st.party_store.snapshot().is_in_shared_watch() {
                    continue;
                }
                if runtime::is_guest_locked(&st.party_store) {
                    ui.set_status_text(
                        if en {
                            "Web player controls are locked by host"
                        } else {
                            "Управление веб-плеером заблокировано хостом"
                        }
                        .into(),
                    );
                    continue;
                }
                let cmd = match action {
                    WebVideoAction::Play => SyncCommand::Play {
                        position: value,
                        seq: 0,
                    },
                    WebVideoAction::Pause => SyncCommand::Pause {
                        position: value,
                        seq: 0,
                    },
                    WebVideoAction::Seek => SyncCommand::Seek {
                        position: value,
                        seq: 0,
                    },
                    WebVideoAction::Rate => SyncCommand::Rate {
                        rate: value,
                        seq: 0,
                    },
                };
                runtime::broadcast_sync(st, cmd);

                let status = match action {
                    WebVideoAction::Play => {
                        if en {
                            format!("Web sync: Play ({})", format_time(value))
                        } else {
                            format!("Веб-синхра: Старт ({})", format_time(value))
                        }
                    }
                    WebVideoAction::Pause => {
                        if en {
                            format!("Web sync: Pause ({})", format_time(value))
                        } else {
                            format!("Веб-синхра: Пауза ({})", format_time(value))
                        }
                    }
                    WebVideoAction::Seek => {
                        if en {
                            format!("Web sync: seek to {}", format_time(value))
                        } else {
                            format!("Веб-синхра: перемотка на {}", format_time(value))
                        }
                    }
                    WebVideoAction::Rate => {
                        if en {
                            format!("Web sync: speed {value:.2}x")
                        } else {
                            format!("Веб-синхра: скорость {value:.2}x")
                        }
                    }
                };
                ui.set_status_text(status.into());
            }
            WebEvent::VideoProgress {
                url,
                title,
                position,
                duration,
                paused,
                player_host,
            } => {
                let position = if position.is_finite() {
                    position.max(0.0)
                } else {
                    0.0
                };
                let duration = if duration.is_finite() {
                    duration.max(0.0)
                } else {
                    0.0
                };
                let effective_title = if !title.is_empty() {
                    title
                } else {
                    st.web_store
                        .snapshot()
                        .page_title
                        .unwrap_or_else(|| display_host(&url))
                };
                if WEB_VIDEO_META_DEDUP.with(|d| d.borrow_mut().should_emit(&url, &player_host)) {
                    st.plugin_manager.emit_custom_event(
                        "web_video_meta",
                        serde_json::json!({
                            "url": url,
                            "title": effective_title,
                            "player_host": player_host,
                            "duration": duration,
                        }),
                    );
                }
                // На паузе шлём position=0.0, чтобы пилюля сразу появилась при загрузке плеера,
                // но автотрекер не сработал ложно на чужом таймкоде до старта воспроизведения.
                st.bus.publish(OpvsEvent::PlaybackProgress {
                    title: effective_title,
                    uri: url,
                    position: if paused { 0.0 } else { position },
                    duration,
                    is_audio: false,
                });
            }
            WebEvent::FullscreenChanged(fs) => {
                let win = ui.window();
                if fs {
                    let was_max = win.is_maximized() || ui.get_is_maximized();
                    WEB_FS_WAS_MAXIMIZED.with(|c| c.set(was_max));
                    if !win.is_fullscreen() {
                        win.set_fullscreen(true);
                    }
                    ui.set_is_fullscreen(true);
                    ui.set_top_osd_visible(false);
                } else {
                    if win.is_fullscreen() {
                        win.set_fullscreen(false);
                    }
                    ui.set_is_fullscreen(false);
                    st.last_top_activity.set(std::time::Instant::now());
                    ui.set_top_osd_visible(true);
                    if WEB_FS_WAS_MAXIMIZED.with(|c| c.replace(false)) {
                        win.set_maximized(true);
                        ui.set_is_maximized(true);
                    }
                    win_drop::ensure_main_window_frame();
                }
            }
            WebEvent::MediaMeta {
                title,
                artist,
                playing,
            } => {
                ui.set_media_title(title.into());
                if !artist.is_empty() {
                    ui.set_status_text(artist.into());
                }
                ui.set_is_playing(playing);
            }
            WebEvent::ExitFullscreenRequested => {
                let win = ui.window();
                if win.is_fullscreen() {
                    win.set_fullscreen(false);
                }
                ui.set_is_fullscreen(false);
                st.last_top_activity.set(std::time::Instant::now());
                ui.set_top_osd_visible(true);
                if WEB_FS_WAS_MAXIMIZED.with(|c| c.replace(false)) {
                    win.set_maximized(true);
                    ui.set_is_maximized(true);
                }
                win_drop::ensure_main_window_frame();
                let _ = st.web_host.exit_dom_fullscreen();
            }
            WebEvent::Hotkey(WebHotkey::ToggleDebug) => {
                let next = !ui.get_debug_open();
                ui.set_debug_open(next);
                win_drop::set_debug_open_flag(next);
            }
            WebEvent::Hotkey(WebHotkey::ToggleControl) => {
                ui.invoke_toggle_control_panel();
            }
            WebEvent::InitFailed(msg) => {
                error!("mod-web: {msg}");
                *st.web_pending_sync.borrow_mut() = None;
                WEB_VIDEO_META_DEDUP.with(|d| d.borrow_mut().clear());
                st.web_store.clear_session();
                ui.set_web_active(false);
                if !ui.get_has_video() {
                    st.bus.publish(OpvsEvent::MediaChanged {
                        title: String::new(),
                        uri: String::new(),
                        duration: 0.0,
                        is_audio: false,
                    });
                }
                ui.set_status_text(format!("WebView2: {msg}").into());
            }
        }
    }
}

/// Применяет входящую команду комнаты к активному веб-плееру.
/// Возвращает `true`, если веб-плеер активен и забрал команду себе.
pub(crate) fn apply_remote_sync_to_web(
    ui: &MainWindow,
    st: &AppState,
    cmd: &SyncCommand,
    one_way_sec: f64,
) -> bool {
    if st.web_store.snapshot().active_url.is_none() {
        return false;
    }
    let en = is_en(st);

    let one_way = if one_way_sec.is_finite() {
        one_way_sec.clamp(0.0, 5.0)
    } else {
        0.0
    };
    let (action, val, label) = match cmd {
        SyncCommand::Play { position, .. } => {
            if !position.is_finite() {
                return true;
            }
            let target = (*position + one_way).max(0.0);
            let lbl = if en {
                format!("Web sync: Play ({})", format_time(target))
            } else {
                format!("Веб-синхра: Старт ({})", format_time(target))
            };
            (WebVideoAction::Play, target, lbl)
        }
        SyncCommand::Pause { position, .. } => {
            if !position.is_finite() {
                return true;
            }
            let target = (*position).max(0.0);
            let lbl = if en {
                format!("Web sync: Pause ({})", format_time(target))
            } else {
                format!("Веб-синхра: Пауза ({})", format_time(target))
            };
            (WebVideoAction::Pause, target, lbl)
        }
        SyncCommand::Seek { position, .. } => {
            if !position.is_finite() {
                return true;
            }
            let target = (*position).max(0.0);
            let lbl = if en {
                format!("Web sync: seek to {}", format_time(target))
            } else {
                format!("Веб-синхра: переход на {}", format_time(target))
            };
            (WebVideoAction::Seek, target, lbl)
        }
        SyncCommand::Rate { rate, .. } => {
            if !rate.is_finite() {
                return true;
            }
            let clamped = rate.clamp(0.25, 4.0);
            let lbl = if en {
                format!("Web sync: speed {clamped:.2}x")
            } else {
                format!("Веб-синхра: скорость {clamped:.2}x")
            };
            (WebVideoAction::Rate, clamped, lbl)
        }
        SyncCommand::StatePing { .. } => return true,
        SyncCommand::MediaChanged { .. }
        | SyncCommand::StreamUrl { .. }
        | SyncCommand::WebUrl { .. } => return false,
    };

    // Если сейчас идёт загрузка нового URL по команде комнаты — складываем синхру в буфер до VideoGrabbed
    {
        let now = Instant::now();
        let mut slot = st.web_pending_sync.borrow_mut();
        if let Some(pending) = slot.as_mut() {
            if pending.is_expired(now) {
                *slot = None;
            } else {
                pending.record(action, val, now);
                if action != WebVideoAction::Rate {
                    let wait_msg = if en {
                        format!("Web sync: waiting for player ({})...", format_time(val))
                    } else {
                        format!("Веб-синхра: ожидание плеера ({})...", format_time(val))
                    };
                    ui.set_status_text(wait_msg.into());
                }
                return true;
            }
        }
    }

    st.web_suppress_until
        .set(Instant::now() + Duration::from_millis(REMOTE_ECHO_SUPPRESS_MS));
    if !st.web_host.apply_video_cmd(action, val) {
        warn!("mod-web: failed to apply remote command {action:?}");
    }
    ui.set_status_text(label.into());
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use opvs_core::AppConfig;

    #[test]
    fn web_video_meta_dedup_suppresses_repeats_and_resets_on_navigation() {
        let mut dedup = WebVideoMetaDedup::default();

        assert!(!dedup.should_emit("", "kodik.info"));
        assert!(!dedup.should_emit("https://anime.example/ep-1", ""));

        assert!(dedup.should_emit("https://anime.example/ep-1", "kodik.info"));
        assert!(!dedup.should_emit("https://anime.example/ep-1", "kodik.info"));

        // Смена балансера внутри той же страницы должна пройти
        assert!(dedup.should_emit("https://anime.example/ep-1", "aniboom.one"));
        assert!(!dedup.should_emit("https://anime.example/ep-1", "aniboom.one"));

        // Повторный UrlChanged на ту же страницу (смена title) не сбрасывает дедуп
        dedup.on_url_changed("https://anime.example/ep-1");
        assert!(!dedup.should_emit("https://anime.example/ep-1", "aniboom.one"));

        // Уход в каталог и возврат на ту же серию снова пропускают web_video_meta
        dedup.on_url_changed("https://anime.example/catalog");
        assert!(dedup.should_emit("https://anime.example/ep-1", "aniboom.one"));

        // Явный сброс при закрытии/повторном открытии веб-сессии
        dedup.clear();
        assert!(dedup.should_emit("https://anime.example/ep-1", "aniboom.one"));
    }

    #[test]
    fn pending_web_sync_compensates_play_preserves_rate_and_expires() {
        let t0 = Instant::now();
        let mut slot = None;

        PendingWebSync::arm(&mut slot, t0);
        assert!(!slot.as_ref().unwrap().has_commands());
        assert!(!slot.as_ref().unwrap().can_flush_on_video_event(t0));
        assert!(slot
            .as_ref()
            .unwrap()
            .can_flush_on_video_event(t0 + Duration::from_millis(PENDING_UNLOAD_GRACE_MS)));

        slot.as_mut().unwrap().record(WebVideoAction::Rate, 1.5, t0);
        slot.as_mut()
            .unwrap()
            .record(WebVideoAction::Play, 100.0, t0);
        assert!(slot.as_ref().unwrap().has_commands());

        let (rate, playback) = slot
            .as_ref()
            .unwrap()
            .resolve(t0 + Duration::from_secs(2))
            .expect("буфер должен быть валиден через 2с");
        assert_eq!(rate, Some(1.5));
        let (act, pos) = playback.unwrap();
        assert_eq!(act, WebVideoAction::Play);
        assert!((pos - 103.0).abs() < 0.01);

        // На паузе время загрузки не докручивает таймкод
        slot.as_mut()
            .unwrap()
            .record(WebVideoAction::Pause, 50.0, t0);
        let (_, paused_pb) = slot
            .as_ref()
            .unwrap()
            .resolve(t0 + Duration::from_secs(4))
            .unwrap();
        assert_eq!(paused_pb, Some((WebVideoAction::Pause, 50.0)));

        // Через 20 секунд буфер протухает
        assert!(slot
            .as_ref()
            .unwrap()
            .resolve(t0 + Duration::from_secs(20))
            .is_none());
    }

    #[test]
    fn url_router_splits_direct_media_and_websites() {
        assert_eq!(
            classify_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            Some(UrlRoute::WebSite(
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()
            ))
        );
        assert_eq!(
            classify_url("youtu.be/dQw4w9WgXcQ"),
            Some(UrlRoute::WebSite("https://youtu.be/dQw4w9WgXcQ".into()))
        );
        assert_eq!(
            classify_url("https://www.netflix.com/watch/80057281"),
            Some(UrlRoute::WebSite(
                "https://www.netflix.com/watch/80057281".into()
            ))
        );
        assert_eq!(
            classify_url("https://cdn.example.com/live/master.m3u8?token=abc"),
            Some(UrlRoute::DirectMedia(
                "https://cdn.example.com/live/master.m3u8?token=abc".into()
            ))
        );
        assert_eq!(
            classify_url("https://cdn.example.com/movie/ep01.mp4"),
            Some(UrlRoute::DirectMedia(
                "https://cdn.example.com/movie/ep01.mp4".into()
            ))
        );
        assert_eq!(
            classify_url("example.org/catalog/item/sample-show"),
            Some(UrlRoute::WebSite(
                "https://example.org/catalog/item/sample-show".into()
            ))
        );
        assert_eq!(classify_url("наруто 2 сезон"), None);
        assert_eq!(classify_url("javascript:alert(1)"), None);
    }

    #[test]
    fn web_layout_uses_full_layer_under_drawers_and_respects_topbar_and_fullscreen() {
        let base = WebLayoutInput {
            win_width_px: 1500,
            win_height_px: 875,
            scale_factor: 1.25, // 1200x700 logical
            ui_scale: 1.0,
            active_nav: 0,
            is_mini: false,
            is_fullscreen: false,
            web_fullscreen: false,
            plugin_task_visible: false,
            party_invite_visible: false,
        };

        // Полноширинный слой без 4px отступов и без сжатия под шторки/док
        let normal = compute_web_layout(base).expect("обычный режим должен показать WebView");
        assert_eq!(
            normal,
            WebBounds {
                x: 0,
                y: 70, // round(56 * 1.0 * 1.25)
                width: 1500,
                height: 805,
            }
        );

        // Полоска задач плагинов и приглашение Watch-Party сдвигают WebView вниз
        let mut with_task = base;
        with_task.plugin_task_visible = true;
        assert_eq!(
            compute_web_layout(with_task),
            Some(WebBounds {
                x: 0,
                y: 113, // round((56 + 34) * 1.0 * 1.25)
                width: 1500,
                height: 762,
            })
        );

        let mut with_invite = base;
        with_invite.party_invite_visible = true;
        assert_eq!(
            compute_web_layout(with_invite),
            Some(WebBounds {
                x: 0,
                y: 113,
                width: 1500,
                height: 762,
            })
        );

        // В мини-плеере полоска задач скрыта
        let mut mini_task = with_task;
        mini_task.is_mini = true;
        assert_eq!(compute_web_layout(mini_task).unwrap().y, 70);

        // Масштабирование TopBar через Theme.ui-scale
        let mut scaled = base;
        scaled.ui_scale = 1.2;
        assert_eq!(
            compute_web_layout(scaled),
            Some(WebBounds {
                x: 0,
                y: 84, // round(56 * 1.2 * 1.25)
                width: 1500,
                height: 791,
            })
        );

        // Вне вкладки плеера WebView скрывается
        let mut other_tab = base;
        other_tab.active_nav = 1;
        assert_eq!(compute_web_layout(other_tab), None);

        // В fullscreen (DOM или окна) WebView занимает 100% окна, оверлеи едут поверх в Layer 4
        let mut fs = base;
        fs.web_fullscreen = true;
        fs.party_invite_visible = true;
        assert_eq!(
            compute_web_layout(fs),
            Some(WebBounds {
                x: 0,
                y: 0,
                width: 1500,
                height: 875,
            })
        );

        // Слишком низкое окно скрывает WebView
        let mut tiny = base;
        tiny.win_height_px = 120; // 120 - 70 = 50 < 90
        assert_eq!(compute_web_layout(tiny), None);
    }

    #[test]
    fn legacy_config_json_migrates_out_mod_yt_and_enables_mod_web() {
        let legacy_json =
            r#"{"theme":"default","volume":75.0,"enabled_modules":["mod-party","mod-yt"]}"#;
        let mut cfg: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(cfg.volume, 75.0);
        assert_eq!(cfg.config_version, 0);
        assert!(cfg.migrate());
        assert!(cfg.enabled_modules.iter().any(|m| m == "mod-web"));
        assert!(!cfg.enabled_modules.iter().any(|m| m == "mod-yt"));
    }
}
