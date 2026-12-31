use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use mod_library::indexer::path_key;
use mod_library::{path_is_in_folder, IndexedFile, LibraryEntry};
use mod_p2p_stream::MeshRole;
use mod_party::protocol::ChatMessage;
use mod_party::{PartyRole, WatchSessionOffer, WatchShareKind};
use opvs_core::config::normalize_bookmark_key;
use opvs_core::{AppConfig, ModuleManager, SearchCancel};
use opvs_ui::{
    FolderTreeItem, IndexedFolderItem, LibraryItem, MainWindow, ModuleItem, PartyChatItem,
    PartyPeerItem, VoiceDeviceItem, WebBookmarkItem,
};
use slint::{ComponentHandle, Image, Model, VecModel};

use crate::thumb_bridge::ThumbManager;
use crate::web_bridge;
use crate::{format_time, has_ext, save_app_config, AppState, AUDIO_EXTS};

const VIRTUAL_OVERSCAN: usize = 12;
const VIRTUAL_HYSTERESIS: usize = 6;
const VIRTUAL_MIN_VISIBLE_FALLBACK: usize = 24;

#[derive(Clone)]
struct VirtualLibraryRow {
    path: String,
    path_key: String,
    title: String,
    subtitle: String,
    meta: String,
    ext: String,
    is_audio: bool,
    in_queue: bool,
    active: bool,
    color_idx: i32,
}

impl VirtualLibraryRow {
    fn to_library_item(&self, thumb: Option<Image>) -> LibraryItem {
        let has_thumb = thumb.is_some();
        LibraryItem {
            path: self.path.clone().into(),
            title: self.title.clone().into(),
            subtitle: self.subtitle.clone().into(),
            meta: self.meta.clone().into(),
            ext: self.ext.clone().into(),
            is_audio: self.is_audio,
            in_queue: self.in_queue,
            active: self.active,
            color_idx: self.color_idx,
            has_thumb,
            thumb: thumb.unwrap_or_default(),
        }
    }
}

/// Состояние виртуального окна Библиотеки: полный отфильтрованный список в RAM
/// и адаптивное скользящее окно карточек в `VecModel<LibraryItem>`.
pub(crate) struct LibraryVirtualState {
    rows: Vec<VirtualLibraryRow>,
    window_offset: usize,
    window_len: usize,
    vis_start: usize,
    vis_end: usize,
    last_query_sig: Option<(i32, String, String)>,
}

impl Default for LibraryVirtualState {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            window_offset: 0,
            window_len: 0,
            vis_start: 0,
            vis_end: VIRTUAL_MIN_VISIBLE_FALLBACK,
            last_query_sig: None,
        }
    }
}

impl LibraryVirtualState {
    fn needs_window_shift(&self, vis_start: usize, vis_end: usize) -> bool {
        let total = self.rows.len();
        if total == 0 {
            return self.window_len > 0 || self.window_offset > 0;
        }
        let win_start = self.window_offset;
        let win_end = win_start.saturating_add(self.window_len);
        if self.window_len == 0 || win_end > total {
            return true;
        }
        let near_top = win_start > 0 && vis_start < win_start.saturating_add(VIRTUAL_HYSTERESIS);
        let near_bottom = win_end < total && vis_end.saturating_add(VIRTUAL_HYSTERESIS) > win_end;
        near_top || near_bottom
    }

    fn materialize_range(
        &self,
        start: usize,
        end: usize,
        thumbs: &mut ThumbManager,
    ) -> Vec<LibraryItem> {
        let lo = start.min(self.rows.len());
        let hi = end.min(self.rows.len());
        let mut out = Vec::with_capacity(hi.saturating_sub(lo));
        for row in &self.rows[lo..hi] {
            let thumb = thumbs.cached_image(&row.path_key);
            out.push(row.to_library_item(thumb));
        }
        out
    }

    pub(super) fn collect_paths(&self, want_audio: Option<bool>) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| want_audio.is_none_or(|wa| r.is_audio == wa))
            .map(|r| r.path.clone())
            .collect()
    }
}

fn compute_virtual_window(vis_start: usize, vis_end: usize, total: usize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let s = vis_start.min(total);
    let min_end = s.saturating_add(VIRTUAL_MIN_VISIBLE_FALLBACK).min(total);
    let e = vis_end.max(min_end).min(total);
    let win_start = s.saturating_sub(VIRTUAL_OVERSCAN);
    let win_end = e.saturating_add(VIRTUAL_OVERSCAN).min(total);
    (win_start, win_end)
}

/// Обновляет виртуальный пул карточек на месте (через `set_row_data` / `push` / `remove`),
/// никогда не вызывая `set_vec` (`model_reset`), чтобы не сбрасывать скролл и переиспользовать виджеты.
fn sync_virtual_model_in_place(model: &VecModel<LibraryItem>, next: Vec<LibraryItem>) {
    let old_len = model.row_count();
    let new_len = next.len();
    let common = old_len.min(new_len);
    let mut iter = next.into_iter();

    for i in 0..common {
        if let Some(item) = iter.next() {
            if model.row_data(i).as_ref() != Some(&item) {
                model.set_row_data(i, item);
            }
        }
    }
    if new_len > old_len {
        for item in iter {
            model.push(item);
        }
    } else if old_len > new_len {
        for i in (new_len..old_len).rev() {
            model.remove(i);
        }
    }
}

pub(super) fn on_library_visible_range_changed(
    ui: &MainWindow,
    st: &AppState,
    start: usize,
    end: usize,
) {
    let mut shift_slice: Option<(usize, Vec<LibraryItem>)> = None;
    let (window_offset, vis_start, vis_end) = {
        let mut vs = st.library_virtual.borrow_mut();
        let total = vs.rows.len();
        let s = start.min(total);
        let e = end.max(s).min(total);
        vs.vis_start = s;
        vs.vis_end = e;

        if vs.needs_window_shift(s, e) {
            let (new_start, new_end) = compute_virtual_window(s, e, total);
            vs.window_offset = new_start;
            vs.window_len = new_end.saturating_sub(new_start);
            let mut thumbs = st.thumbs.borrow_mut();
            let items = vs.materialize_range(new_start, new_end, &mut thumbs);
            shift_slice = Some((new_start, items));
        }
        (vs.window_offset, s, e)
    };

    if let Some((new_offset, items)) = shift_slice {
        ui.set_library_window_offset(new_offset as i32);
        sync_virtual_model_in_place(&st.library_model, items);
    }

    st.thumbs
        .borrow_mut()
        .set_visible_range(vis_start, vis_end, window_offset, &st.library_model);
}

fn localized_module_meta(id: &str, name: &str, description: &str, is_en: bool) -> (String, String) {
    if !is_en {
        return (name.to_string(), description.to_string());
    }
    let pair = match id {
        "mod-library" => (
            "Library & Queue",
            "Folder indexer, watch history, queue & floating playlist",
        ),
        "mod-party" => (
            "Watch-Party & Syncplay",
            "E2EE rooms (ECDH + AES-GCM), Dual-Active WSS, WebRTC P2P sync & chat",
        ),
        "mod-voice" => (
            "Voice Chat (DSP + P2P)",
            "Opus WebRTC mesh, RNNoise denoiser, noise gate, compressor & ducking",
        ),
        "mod-p2p-stream" => (
            "P2P File Stream (NVENC)",
            "Direct P2P streaming of local files via WebRTC without server uploads",
        ),
        "mod-web" => (
            "Web Cinema & AdBlock",
            "DRM WebView2 for YouTube, Netflix, Spotify & streaming sites with uBlock",
        ),
        _ => (name, description),
    };
    (pair.0.to_string(), pair.1.to_string())
}

pub(crate) fn build_module_items(manager: &ModuleManager, is_en: bool) -> Vec<ModuleItem> {
    manager
        .list()
        .into_iter()
        .map(|(meta, enabled)| {
            let (name, description) =
                localized_module_meta(meta.id, meta.name, meta.description, is_en);
            ModuleItem {
                id: meta.id.into(),
                name: name.into(),
                description: description.into(),
                enabled,
            }
        })
        .collect()
}

pub(crate) fn sync_turn_ui(ui: &MainWindow, st: &AppState, status_override: Option<&str>) {
    let masked = st.turn_settings.borrow().masked();
    if masked.mode != opvs_core::TurnMode::Default {
        *st.last_custom_turn_mode.borrow_mut() = masked.mode.as_str().to_string();
    }
    ui.set_turn_mode(masked.mode.to_index());
    ui.set_turn_expressturn_user(masked.expressturn_user.into());
    ui.set_turn_expressturn_pass(masked.expressturn_pass.into());
    ui.set_turn_cf_token_id(masked.cloudflare_token_id.into());
    ui.set_turn_cf_api_token(masked.cloudflare_api_token.into());
    ui.set_turn_custom_json(masked.custom_json.into());

    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let status = status_override.map(str::to_string).unwrap_or_else(|| {
        let count = st.active_ice_servers.borrow().len();
        if is_en {
            format!("Mode: {} • {count} ICE", masked.mode.as_str())
        } else {
            format!("Режим: {} • {count} ICE", masked.mode.as_str())
        }
    });
    ui.set_turn_status(status.into());
}

pub(crate) fn persist_app_config_now(st: &AppState) {
    let mgr = match st.manager.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    let enabled_modules = mgr
        .list()
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(m, _)| m.id.to_string())
        .collect();
    drop(mgr);

    let web_stats = st.web_store.adblock().stats();
    let voice_snap = st.voice_store.snapshot();
    let raw_max = st.volume_max.get();
    let volume_max = if raw_max.is_finite() {
        raw_max.clamp(50.0, 130.0)
    } else {
        100.0
    };
    let raw_vol = st.user_volume.get();
    let volume = if raw_vol.is_finite() {
        raw_vol.clamp(0.0, volume_max)
    } else {
        100.0_f32.min(volume_max)
    };
    let cfg = AppConfig {
        config_version: opvs_core::config::CURRENT_CONFIG_VERSION,
        language: st.config_language.borrow().clone(),
        theme: st.config_theme.borrow().clone(),
        accent: st.config_accent.borrow().clone(),
        skin_texture: st.config_skin_texture.borrow().clone(),
        volume,
        volume_max,
        enabled_modules,
        enabled_plugins: st.enabled_plugins.borrow().clone(),
        turn_settings: st.turn_settings.borrow().clone(),
        last_custom_turn_mode: st.last_custom_turn_mode.borrow().clone(),
        ice_servers: st.own_ice_servers.borrow().clone(),
        web_blocker: web_stats.active_blocker.as_str().to_string(),
        web_extension_path: web_stats.extension_path.unwrap_or_default(),
        web_bookmarks: st.web_bookmarks.borrow().clone(),
        indexed_folders: st.library_store.indexed_folders(),
        window_geometry: st.window_geometry.borrow().clone(),
        desktop: st.desktop_settings.borrow().clone(),
        updates: st.updates_settings.borrow().clone(),
        ui_layout: st.ui_layout.borrow().clone(),
        audio_hifi: st.audio_hifi.borrow().clone(),
        keymap: st.keymap.borrow().clone(),
        voice_input_device: voice_snap.selected_input,
        voice_output_device: voice_snap.selected_output,
    };
    save_app_config(&st.paths.config_file(), &cfg);
}

pub(super) fn current_route_label(st: &AppState) -> &'static str {
    if st.party_mesh.is_using_relay()
        || st.voice_mesh.is_using_relay()
        || st.stream_mesh.is_using_relay()
    {
        "TURN"
    } else if st.party_mesh.connected_peers() > 0
        || st.voice_mesh.connected_peers() > 0
        || st.stream_mesh.connected_peers() > 0
    {
        "P2P"
    } else {
        "WSS"
    }
}

const CHAT_TOAST_TTL_MS: u64 = 4500;

/// Отслеживает непрочитанные сообщения чата и срок жизни превью-тоста.
#[derive(Default)]
pub(crate) struct ChatUnreadState {
    room_id: String,
    last_seen_id: u64,
    unread_count: u32,
    toast_shown_at: Option<Instant>,
}

impl ChatUnreadState {
    fn is_notifiable(msg: &ChatMessage, local_peer_id: &str) -> bool {
        if !msg.is_system {
            msg.sender_id != local_peer_id
        } else {
            matches!(msg.sender_name.as_str(), "Reaction" | "Реакция")
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn mark_read(&mut self, latest_chat_id: u64) {
        self.last_seen_id = self.last_seen_id.max(latest_chat_id);
        self.unread_count = 0;
        self.toast_shown_at = None;
    }

    fn sync(
        &mut self,
        in_room: bool,
        room_id: &str,
        local_peer_id: &str,
        chat: &[ChatMessage],
        chat_open: bool,
        now: Instant,
    ) -> (u32, Option<(String, String)>, bool) {
        if !in_room || room_id.is_empty() {
            let had_state =
                !self.room_id.is_empty() || self.unread_count > 0 || self.toast_shown_at.is_some();
            self.reset();
            return (0, None, had_state);
        }

        let max_id = chat.iter().map(|m| m.id).max().unwrap_or(0);
        if self.room_id != room_id {
            self.room_id = room_id.to_string();
            self.last_seen_id = max_id;
            self.unread_count = 0;
            self.toast_shown_at = None;
            return (0, None, true);
        }

        if chat_open {
            let clear_toast = self.toast_shown_at.is_some();
            self.mark_read(max_id);
            return (0, None, clear_toast);
        }

        let mut latest_toast: Option<(String, String)> = None;
        for msg in chat {
            if msg.id <= self.last_seen_id {
                continue;
            }
            if Self::is_notifiable(msg, local_peer_id) {
                self.unread_count = self.unread_count.saturating_add(1);
                latest_toast = Some((msg.sender_name.clone(), msg.text.clone()));
            }
        }
        self.last_seen_id = self.last_seen_id.max(max_id);

        if latest_toast.is_some() {
            self.toast_shown_at = Some(now);
        }
        (self.unread_count, latest_toast, false)
    }

    pub(crate) fn poll_toast_expired(&mut self, now: Instant) -> bool {
        if self.toast_shown_at.is_some_and(|t| {
            now.saturating_duration_since(t) >= Duration::from_millis(CHAT_TOAST_TTL_MS)
        }) {
            self.toast_shown_at = None;
            return true;
        }
        false
    }
}

fn chat_model_matches(model: &VecModel<PartyChatItem>, chat: &[ChatMessage]) -> bool {
    if model.row_count() != chat.len() {
        return false;
    }
    if chat.is_empty() {
        return true;
    }
    let matches_at = |idx: usize| -> bool {
        let Some(cur) = model.row_data(idx) else {
            return false;
        };
        let m = &chat[idx];
        cur.is_system == m.is_system
            && cur.sender.as_str() == m.sender_name
            && cur.text.as_str() == m.text
    };
    matches_at(chat.len() - 1) && matches_at(0)
}

pub(crate) fn sync_all_ui(ui: &MainWindow, st: &AppState) {
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let mgr_opt = match st.manager.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    if let Some(mgr) = mgr_opt {
        let next = build_module_items(&mgr, is_en);
        drop(mgr);
        if st.modules_model.row_count() != next.len()
            || !(0..next.len()).all(|i| st.modules_model.row_data(i).as_ref() == Some(&next[i]))
        {
            st.modules_model.set_vec(next);
        }
    }
    sync_party_ui(ui, st);
    sync_voice_ui(ui, st);
    sync_p2p_ui(ui, st);
    sync_indexer_ui(ui, st);
    sync_library_ui(ui, st);
    sync_web_ui(ui, st);
    super::plugins::sync_plugins_ui(ui, st);
    super::updates::sync_updates_ui(ui, st);
    super::hotkeys::sync_hotkeys_ui(ui, st);
}

pub(super) fn sync_indexer_ui(ui: &MainWindow, st: &AppState) {
    let idx = st.library_store.indexer().status();
    let folders = st.library_store.indexed_folders();
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");

    let items: Vec<IndexedFolderItem> = folders
        .iter()
        .map(|p| {
            let name = Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| p.clone());
            IndexedFolderItem {
                path: p.clone().into(),
                name: name.into(),
            }
        })
        .collect::<Vec<_>>();
    st.indexed_folders_model.set_vec(items);

    let status_label = if folders.is_empty() {
        if is_en {
            "No folders selected".to_string()
        } else {
            "Папки не выбраны".to_string()
        }
    } else if idx.scanning {
        if is_en {
            format!("Scanning {} folder(s)...", folders.len())
        } else {
            format!("Сканирование {} папок...", folders.len())
        }
    } else if is_en {
        format!(
            "{} files ({} audio • {} video) • {} ms",
            idx.total_files, idx.audio_files, idx.video_files, idx.last_scan_ms
        )
    } else {
        format!(
            "{} файлов ({} аудио • {} видео) • {} мс",
            idx.total_files, idx.audio_files, idx.video_files, idx.last_scan_ms
        )
    };

    ui.set_index_scanning(idx.scanning);
    ui.set_index_total_files(idx.total_files as i32);
    ui.set_index_status_label(status_label.into());
}

fn sync_web_bookmarks_model(st: &AppState) {
    let next: Vec<WebBookmarkItem> = st
        .web_bookmarks
        .borrow()
        .iter()
        .map(|b| WebBookmarkItem {
            title: b.title.clone().into(),
            url: b.url.clone().into(),
            host: web_bridge::display_host(&b.url).into(),
        })
        .collect::<Vec<_>>();
    let model = &st.web_bookmarks_model;
    if model.row_count() == next.len()
        && (0..next.len()).all(|i| model.row_data(i).as_ref() == Some(&next[i]))
    {
        return;
    }
    model.set_vec(next);
}

pub(crate) fn sync_web_ui(ui: &MainWindow, st: &AppState) {
    let snap = st.web_store.snapshot();
    let ab = st.web_store.adblock().stats();
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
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
    let bookmarked = snap
        .active_url
        .as_deref()
        .map(|u| {
            let key = normalize_bookmark_key(u);
            st.web_bookmarks
                .borrow()
                .iter()
                .any(|b| normalize_bookmark_key(&b.url) == key)
        })
        .unwrap_or(false);
    sync_web_bookmarks_model(st);
    ui.set_web_enabled(mod_on);
    ui.set_adblock_enabled(mod_on && !whitelisted);
    ui.set_web_active(snap.active_url.is_some());
    ui.set_web_whitelisted(whitelisted);
    ui.set_web_bookmarked(bookmarked);
    ui.set_web_blocker(ab.active_blocker.as_str().into());
    let stats_label = if is_en {
        format!("{} rules • {} blocked", ab.rules, ab.blocked)
    } else {
        format!("{} правил • {} заблок.", ab.rules, ab.blocked)
    };
    ui.set_web_stats_label(stats_label.into());
}

pub(super) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_progress_meta(pos: f64, dur: f64) -> String {
    if dur <= 0.0 {
        return String::new();
    }
    if mod_library::should_remember_resume(pos, dur) {
        format!("{} / {}", format_time(pos), format_time(dur))
    } else {
        format_time(dur)
    }
}

fn make_entry_virtual_row(
    e: &LibraryEntry,
    active_key: &str,
    in_queue: bool,
    color_idx: i32,
    is_en: bool,
) -> VirtualLibraryRow {
    let p = Path::new(&e.path);
    let is_audio = has_ext(p, AUDIO_EXTS);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_uppercase())
        .unwrap_or_else(|| if is_audio { "AUD".into() } else { "VID".into() });
    let clean_title = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| e.title.clone());
    let subtitle = p
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            if is_audio {
                if is_en { "Audio" } else { "Аудио" }.into()
            } else {
                if is_en { "Video" } else { "Видео" }.into()
            }
        });
    let key = path_key(&e.path);
    let active = !active_key.is_empty() && key == active_key;
    VirtualLibraryRow {
        path: e.path.clone(),
        path_key: key,
        title: clean_title,
        subtitle,
        meta: format_progress_meta(e.last_position, e.duration),
        ext,
        is_audio,
        in_queue,
        active,
        color_idx,
    }
}

fn make_indexed_virtual_row(
    f: &IndexedFile,
    key: String,
    active_key: &str,
    in_queue: bool,
    history_entry: Option<&LibraryEntry>,
    color_idx: i32,
) -> VirtualLibraryRow {
    let meta = if let Some(h) = history_entry.filter(|h| h.duration > 0.0) {
        format_progress_meta(h.last_position, h.duration)
    } else if f.duration_sec > 0.0 {
        format_time(f.duration_sec)
    } else {
        String::new()
    };
    let active = !active_key.is_empty() && key == active_key;
    VirtualLibraryRow {
        path: f.path.clone(),
        path_key: key,
        title: f.title.clone(),
        subtitle: f.display_subtitle(),
        meta,
        ext: f.ext.clone(),
        is_audio: f.is_audio,
        in_queue,
        active,
        color_idx,
    }
}

fn build_entry_virtual_rows(
    entries: &[LibraryEntry],
    active_key: &str,
    filter: &str,
    in_queue: bool,
    is_en: bool,
) -> Vec<VirtualLibraryRow> {
    let needle = filter.trim().to_lowercase();
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| needle.is_empty() || e.title.to_lowercase().contains(&needle))
        .map(|(i, e)| make_entry_virtual_row(e, active_key, in_queue, (i % 6) as i32, is_en))
        .collect()
}

fn build_library_items(
    entries: &[LibraryEntry],
    active_key: &str,
    filter: &str,
    in_queue: bool,
    is_en: bool,
) -> Vec<LibraryItem> {
    build_entry_virtual_rows(entries, active_key, filter, in_queue, is_en)
        .into_iter()
        .map(|row| row.to_library_item(None))
        .collect()
}

/// Точечно обновляет модель без `set_vec`, чтобы не сбрасывать скролл `Flickable`.
fn patch_library_model(model: &VecModel<LibraryItem>, next: Vec<LibraryItem>) {
    if model.row_count() == next.len() {
        let same_paths = (0..next.len()).all(|i| {
            model
                .row_data(i)
                .map(|old| old.path == next[i].path)
                .unwrap_or(false)
        });
        if same_paths {
            for (i, item) in next.into_iter().enumerate() {
                if let Some(old) = model.row_data(i) {
                    if old != item {
                        model.set_row_data(i, item);
                    }
                }
            }
            return;
        }
    }
    model.set_vec(next);
}

/// Обновляет только строку прогресса активного файла без пересборки моделей и сброса скролла.
pub(super) fn update_progress_in_models(st: &AppState, path: &str, pos: f64, dur: f64) {
    if path.is_empty() || dur <= 0.0 {
        return;
    }
    let key = path_key(path);
    let meta = format_progress_meta(pos, dur);
    {
        let mut vs = st.library_virtual.borrow_mut();
        for row in &mut vs.rows {
            if row.path_key == key {
                row.meta = meta.clone();
                break;
            }
        }
    }
    let meta_str: slint::SharedString = meta.into();
    for model in [&st.library_model, &st.queue_model, &st.history_model] {
        let count = model.row_count();
        for i in 0..count {
            if let Some(mut item) = model.row_data(i) {
                if path_key(item.path.as_str()) == key {
                    if item.meta != meta_str {
                        item.meta = meta_str.clone();
                        model.set_row_data(i, item);
                    }
                    break;
                }
            }
        }
    }
}

fn patch_folder_tree_model(model: &VecModel<FolderTreeItem>, next: Vec<FolderTreeItem>) {
    if model.row_count() == next.len() {
        let same_keys = (0..next.len()).all(|i| {
            model
                .row_data(i)
                .map(|old| old.key == next[i].key)
                .unwrap_or(false)
        });
        if same_keys {
            for (i, item) in next.into_iter().enumerate() {
                if let Some(old) = model.row_data(i) {
                    if old != item {
                        model.set_row_data(i, item);
                    }
                }
            }
            return;
        }
    }
    model.set_vec(next);
}

pub(super) fn sync_folder_trees_ui(ui: &MainWindow, st: &AppState) {
    let indexer = st.library_store.indexer();
    let idx_status = indexer.status();
    let active_filter = ui.get_library_filter();
    let selected_folder = ui.get_library_selected_folder().to_string();

    let video_has = idx_status.video_files > 0;
    let audio_has = idx_status.audio_files > 0;
    ui.set_library_video_has_folders(video_has);
    ui.set_library_audio_has_folders(audio_has);

    if !video_has && ui.get_library_video_tree_expanded() {
        ui.set_library_video_tree_expanded(false);
    }
    if !audio_has && ui.get_library_audio_tree_expanded() {
        ui.set_library_audio_tree_expanded(false);
    }

    let video_items = if video_has && ui.get_library_video_tree_expanded() {
        let exp = st.video_expanded_folders.borrow();
        indexer
            .folder_tree(false, &exp)
            .into_iter()
            .map(|n| {
                let active =
                    active_filter == 3 && !selected_folder.is_empty() && n.key == selected_folder;
                FolderTreeItem {
                    key: n.key.into(),
                    name: n.name.into(),
                    depth: n.depth as i32,
                    count: n.file_count as i32,
                    has_children: n.has_children,
                    expanded: n.expanded,
                    active,
                }
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    patch_folder_tree_model(&st.library_video_folders_model, video_items);

    let audio_items = if audio_has && ui.get_library_audio_tree_expanded() {
        let exp = st.audio_expanded_folders.borrow();
        indexer
            .folder_tree(true, &exp)
            .into_iter()
            .map(|n| {
                let active =
                    active_filter == 4 && !selected_folder.is_empty() && n.key == selected_folder;
                FolderTreeItem {
                    key: n.key.into(),
                    name: n.name.into(),
                    depth: n.depth as i32,
                    count: n.file_count as i32,
                    has_children: n.has_children,
                    expanded: n.expanded,
                    active,
                }
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    patch_folder_tree_model(&st.library_audio_folders_model, audio_items);
}

pub(super) fn sync_library_ui(ui: &MainWindow, st: &AppState) {
    sync_folder_trees_ui(ui, st);
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let current_path = st.current_path.borrow().clone();
    let active_key = if current_path.is_empty() {
        String::new()
    } else {
        path_key(&current_path)
    };
    let (enabled, queue, history) = st.library_store.snapshot();
    let search = ui.get_library_search_query().to_string();
    let active_filter = ui.get_library_filter();
    let selected_folder_raw = ui.get_library_selected_folder().to_string();
    let indexer = st.library_store.indexer();
    let idx_status = indexer.status();

    let queue_keys: HashSet<String> = queue.iter().map(|e| path_key(&e.path)).collect();
    let history_map: HashMap<String, &LibraryEntry> =
        history.iter().map(|e| (path_key(&e.path), e)).collect();

    // Объединяем очередь + историю для уникальных файлов вне индекса
    let mut local_entries: Vec<(&LibraryEntry, bool)> = Vec::new();
    let mut local_seen = HashSet::new();
    for e in &queue {
        if local_seen.insert(path_key(&e.path)) {
            local_entries.push((e, true));
        }
    }
    for e in &history {
        if local_seen.insert(path_key(&e.path)) {
            local_entries.push((e, false));
        }
    }

    let mut extra_audio = 0usize;
    let mut extra_video = 0usize;
    for (e, _) in &local_entries {
        if !indexer.contains_path(&e.path) {
            if has_ext(Path::new(&e.path), AUDIO_EXTS) {
                extra_audio += 1;
            } else {
                extra_video += 1;
            }
        }
    }
    let count_audio = (idx_status.audio_files + extra_audio) as i32;
    let count_video = (idx_status.video_files + extra_video) as i32;
    let count_all = count_audio + count_video;
    let count_queue = queue.len() as i32;
    let count_history = history.len() as i32;

    let needle = search.trim().to_lowercase();
    let mut all_rows: Vec<VirtualLibraryRow> = Vec::new();
    let mut shown_keys: HashSet<String> = HashSet::new();

    match active_filter {
        1 => {
            all_rows = build_entry_virtual_rows(&queue, &active_key, &search, true, is_en);
        }
        2 => {
            all_rows = build_entry_virtual_rows(&history, &active_key, &search, false, is_en);
        }
        _ => {
            let only_audio = match active_filter {
                3 => Some(false),
                4 => Some(true),
                _ => None,
            };
            let folder_filter = if matches!(active_filter, 3 | 4) && !selected_folder_raw.is_empty()
            {
                Some(selected_folder_raw.as_str())
            } else {
                None
            };
            let cancel = SearchCancel::new();

            // 1. Полная отфильтрованная выборка из индексера (без потолка, для виртуального окна)
            for file in
                indexer.query_all_filtered_in_folder(&search, only_audio, folder_filter, &cancel)
            {
                let key = path_key(&file.path);
                if shown_keys.insert(key.clone()) {
                    let in_q = queue_keys.contains(&key);
                    let hist = history_map.get(&key).copied();
                    let color_idx = (all_rows.len() % 6) as i32;
                    all_rows.push(make_indexed_virtual_row(
                        &file,
                        key,
                        &active_key,
                        in_q,
                        hist,
                        color_idx,
                    ));
                }
            }

            // 2. Добиваем файлами из очереди/истории, которых нет в проиндексированных папках
            for (e, in_q) in &local_entries {
                let is_aud = has_ext(Path::new(&e.path), AUDIO_EXTS);
                if let Some(want_aud) = only_audio {
                    if is_aud != want_aud {
                        continue;
                    }
                }
                if let Some(fk) = folder_filter {
                    if !path_is_in_folder(&e.path, fk) {
                        continue;
                    }
                }
                if !needle.is_empty() && !e.title.to_lowercase().contains(&needle) {
                    continue;
                }
                let key = path_key(&e.path);
                if shown_keys.insert(key) {
                    let color_idx = (all_rows.len() % 6) as i32;
                    all_rows.push(make_entry_virtual_row(
                        e,
                        &active_key,
                        *in_q,
                        color_idx,
                        is_en,
                    ));
                }
            }
        }
    }

    let total_count = all_rows.len();
    let query_sig = (active_filter, selected_folder_raw, search);
    let (reset_scroll, win_start, vis_start, vis_end, window_items) = {
        let mut vs = st.library_virtual.borrow_mut();
        let reset = match &vs.last_query_sig {
            Some(prev) => *prev != query_sig,
            None => false,
        };
        vs.last_query_sig = Some(query_sig);
        vs.rows = all_rows;

        if reset {
            vs.vis_start = 0;
            vs.vis_end = VIRTUAL_MIN_VISIBLE_FALLBACK.min(total_count);
        } else {
            vs.vis_start = vs.vis_start.min(total_count);
            vs.vis_end = vs.vis_end.max(vs.vis_start).min(total_count);
        }

        let (ws, we) = compute_virtual_window(vs.vis_start, vs.vis_end, total_count);
        vs.window_offset = ws;
        vs.window_len = we.saturating_sub(ws);
        let mut thumbs = st.thumbs.borrow_mut();
        let items = vs.materialize_range(ws, we, &mut thumbs);
        (reset, ws, vs.vis_start, vs.vis_end, items)
    };

    ui.set_library_enabled(enabled);
    ui.set_count_all(count_all);
    ui.set_queue_count(count_queue);
    ui.set_count_history(count_history);
    ui.set_count_video(count_video);
    ui.set_count_audio(count_audio);
    ui.set_library_total_count(total_count as i32);
    ui.set_library_window_offset(win_start as i32);
    if reset_scroll {
        ui.set_library_scroll_reset_seq(ui.get_library_scroll_reset_seq().wrapping_add(1));
    }

    sync_virtual_model_in_place(&st.library_model, window_items);
    st.thumbs
        .borrow_mut()
        .sync_window_immediate(win_start, vis_start, vis_end, &st.library_model);

    patch_library_model(
        &st.queue_model,
        build_library_items(&queue, &active_key, "", true, is_en),
    );
    patch_library_model(
        &st.history_model,
        build_library_items(&history, &active_key, "", false, is_en),
    );
    super::playlist::sync_playlist_ui(ui, st);
}

fn build_voice_device_items(
    devices: &[String],
    selected: &str,
    default_name: &str,
    is_en: bool,
) -> Vec<VoiceDeviceItem> {
    let default_label = if default_name.is_empty() {
        if is_en {
            "System Default".to_string()
        } else {
            "По умолчанию (система)".to_string()
        }
    } else if is_en {
        format!("Default ({default_name})")
    } else {
        format!("По умолчанию ({default_name})")
    };

    let mut out = Vec::with_capacity(devices.len() + 2);
    out.push(VoiceDeviceItem {
        id: "".into(),
        label: default_label.into(),
        active: selected.is_empty(),
    });

    let mut selected_found = selected.is_empty();
    for dev in devices {
        let is_active = !selected.is_empty() && dev == selected;
        if is_active {
            selected_found = true;
        }
        out.push(VoiceDeviceItem {
            id: dev.clone().into(),
            label: dev.clone().into(),
            active: is_active,
        });
    }

    if !selected_found {
        let offline_label = if is_en {
            format!("{selected} (offline)")
        } else {
            format!("{selected} (откл.)")
        };
        out.push(VoiceDeviceItem {
            id: selected.into(),
            label: offline_label.into(),
            active: true,
        });
    }

    out
}

fn sync_voice_device_model(model: &VecModel<VoiceDeviceItem>, next: Vec<VoiceDeviceItem>) {
    if model.row_count() == next.len()
        && (0..next.len()).all(|i| model.row_data(i).as_ref() == Some(&next[i]))
    {
        return;
    }
    model.set_vec(next);
}

pub(super) fn sync_voice_ui(ui: &MainWindow, st: &AppState) {
    let snap = st.voice_store.snapshot();
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");

    let input_header = if snap.selected_input.is_empty() {
        let label = snap.active_input_label();
        if label.is_empty() {
            String::new()
        } else if is_en {
            format!("Auto: {label}")
        } else {
            format!("Авто: {label}")
        }
    } else {
        snap.active_input_label().to_string()
    };

    let output_header = if snap.selected_output.is_empty() {
        let label = snap.active_output_label();
        if label.is_empty() {
            String::new()
        } else if is_en {
            format!("Auto: {label}")
        } else {
            format!("Авто: {label}")
        }
    } else {
        snap.active_output_label().to_string()
    };

    sync_voice_device_model(
        &st.voice_inputs_model,
        build_voice_device_items(
            &snap.devices.inputs,
            &snap.selected_input,
            &snap.devices.default_input,
            is_en,
        ),
    );
    sync_voice_device_model(
        &st.voice_outputs_model,
        build_voice_device_items(
            &snap.devices.outputs,
            &snap.selected_output,
            &snap.devices.default_output,
            is_en,
        ),
    );

    ui.set_voice_enabled(snap.enabled);
    ui.set_voice_in_call(st.voice_mesh.is_active());
    ui.set_voice_peers(st.voice_mesh.connected_peers() as i32);
    ui.set_voice_active(snap.active);
    ui.set_voice_loopback(snap.loopback);
    ui.set_voice_muted(snap.muted);
    ui.set_voice_deafened(snap.deafened);
    ui.set_voice_speaking(snap.speaking || snap.remote_speaking);
    ui.set_voice_mic_level(snap.mic_level);
    ui.set_voice_input_name(input_header.into());
    ui.set_voice_output_name(output_header.into());
    ui.set_voice_rnnoise(snap.dsp.rnnoise_enabled);
    ui.set_voice_gate(snap.dsp.gate_enabled);
    ui.set_voice_gate_db(snap.dsp.gate_threshold_db.round() as i32);
    ui.set_voice_compressor(snap.dsp.compressor_enabled);
    ui.set_voice_ducking(snap.dsp.ducking_enabled);
}

pub(super) fn sync_p2p_ui(ui: &MainWindow, st: &AppState) {
    let role = st.stream_mesh.role();
    let broadcasting = role == MeshRole::Host && st.stream_mesh.is_active();
    let watching = role == MeshRole::Guest && st.stream_mesh.is_active();
    let codec = if broadcasting {
        st.stream_mesh.codec_label()
    } else if watching {
        st.guest_stream_session.borrow().codec_label.clone()
    } else {
        String::new()
    };
    let viewers = if broadcasting {
        st.stream_mesh.connected_peers()
    } else {
        0
    };
    st.stream_store
        .set_broadcast_state(broadcasting, codec.clone(), viewers);
    st.stream_store.set_watching_state(watching, codec.clone());

    ui.set_p2p_enabled(st.stream_store.is_active());
    ui.set_p2p_broadcasting(broadcasting);
    ui.set_p2p_watching(watching);
    ui.set_p2p_codec_label(codec.into());
    ui.set_p2p_viewers(viewers as i32);
}

fn watch_kind_badge(kind: WatchShareKind, is_en: bool) -> &'static str {
    match (kind, is_en) {
        (WatchShareKind::SyncplayLocal, _) => "SYNCPLAY",
        (WatchShareKind::SyncplayStream, true) => "STREAM",
        (WatchShareKind::SyncplayStream, false) => "ПОТОК",
        (WatchShareKind::P2pStream, _) => "P2P",
        (WatchShareKind::WebTheater, true) => "WEB",
        (WatchShareKind::WebTheater, false) => "ВЕБ",
    }
}

fn format_watch_offer_detail(offer: &WatchSessionOffer, is_en: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    match offer.kind {
        WatchShareKind::P2pStream => {
            if !offer.codec_label.is_empty() {
                parts.push(offer.codec_label.clone());
            }
            if offer.multi_audio {
                parts.push(
                    if is_en {
                        "Multi-Audio"
                    } else {
                        "Мульти-звук"
                    }
                    .into(),
                );
            }
        }
        WatchShareKind::WebTheater | WatchShareKind::SyncplayStream => {
            if !offer.url.is_empty() {
                parts.push(web_bridge::display_host(&offer.url));
            }
        }
        WatchShareKind::SyncplayLocal => {
            if offer.duration > 0.0 {
                parts.push(format!(
                    "{} / {}",
                    format_time(offer.position),
                    format_time(offer.duration)
                ));
            } else if offer.position > 0.5 {
                parts.push(format_time(offer.position));
            }
        }
    }
    if offer.kind != WatchShareKind::SyncplayLocal && offer.position > 0.5 {
        parts.push(format_time(offer.position));
    }
    parts.join(" • ")
}

pub(super) fn sync_party_ui(ui: &MainWindow, st: &AppState) {
    let snap = st.party_store.snapshot();
    let ws = st.party_transport.status();
    let route = current_route_label(st);
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");

    let in_shared = snap.is_in_shared_watch();
    let is_watch_host = snap.is_watch_host();
    let can_share = snap.can_share_watch();

    ui.set_party_enabled(snap.enabled);
    ui.set_party_in_room(snap.in_room);
    ui.set_party_room_id(snap.room_id.as_str().into());
    ui.set_party_fingerprint(snap.room_fingerprint.into());
    ui.set_party_is_host(snap.is_host);
    ui.set_party_local_ready(snap.local_ready);
    ui.set_party_controls_locked(snap.controls_locked);

    ui.set_party_watch_in_shared(in_shared);
    ui.set_party_watch_is_initiator(is_watch_host);
    ui.set_party_watch_can_share(can_share);
    if let Some(offer) = snap.active_watch_offer.as_ref() {
        ui.set_party_watch_has_active(true);
        ui.set_party_watch_kind_label(watch_kind_badge(offer.kind, is_en).into());
        ui.set_party_watch_host_name(offer.host_nickname.clone().into());
        ui.set_party_watch_title(offer.title.clone().into());
        ui.set_party_watch_detail(format_watch_offer_detail(offer, is_en).into());
    } else {
        ui.set_party_watch_has_active(false);
        ui.set_party_watch_kind_label("".into());
        ui.set_party_watch_host_name("".into());
        ui.set_party_watch_title("".into());
        ui.set_party_watch_detail("".into());
    }

    if let Some(inv) = snap.pending_watch_invite.as_ref() {
        ui.set_party_invite_visible(true);
        ui.set_party_invite_kind_label(watch_kind_badge(inv.kind, is_en).into());
        ui.set_party_invite_host_name(inv.host_nickname.clone().into());
        ui.set_party_invite_title(inv.title.clone().into());
        ui.set_party_invite_detail(format_watch_offer_detail(inv, is_en).into());
    } else {
        ui.set_party_invite_visible(false);
        ui.set_party_invite_kind_label("".into());
        ui.set_party_invite_host_name("".into());
        ui.set_party_invite_title("".into());
        ui.set_party_invite_detail("".into());
    }

    let (wss_label, online) = if !ws.active {
        (if is_en { "Offline" } else { "Оффлайн" }.to_string(), false)
    } else if ws.connected_brokers > 0 {
        (
            format!("WSS: {}/{}", ws.connected_brokers, ws.total_brokers),
            true,
        )
    } else if is_en {
        (format!("Connecting 0/{}...", ws.total_brokers), false)
    } else {
        (format!("Подключение 0/{}...", ws.total_brokers), false)
    };
    ui.set_party_wss_status(wss_label.into());
    ui.set_party_wss_online(online);

    let ping_label = if !snap.in_room {
        String::new()
    } else if let Some(ms) = snap.worst_rtt_ms {
        if is_en {
            format!("{ms} ms • {route}")
        } else {
            format!("{ms} мс • {route}")
        }
    } else if snap.peers.len() > 1 {
        format!("... • {route}")
    } else {
        format!("— • {route}")
    };
    ui.set_party_ping_label(ping_label.into());

    let local_id = snap.local_peer_id;
    let peer_rtts = snap.peer_rtts;
    st.party_peers_model.set_vec(
        snap.peers
            .into_iter()
            .map(|p| {
                let is_local = p.peer_id == local_id;
                let lat = if is_local {
                    -1
                } else {
                    peer_rtts.get(&p.peer_id).map(|&ms| ms as i32).unwrap_or(-1)
                };
                PartyPeerItem {
                    peer_id: p.peer_id.into(),
                    nickname: p.nickname.into(),
                    is_host: p.role == PartyRole::Host,
                    ready: p.ready,
                    watching: p.watch_session_id.is_some(),
                    sas_code: if is_local {
                        "".into()
                    } else {
                        p.sas_code.into()
                    },
                    latency_ms: lat,
                }
            })
            .collect::<Vec<_>>(),
    );

    if !snap.in_room && ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 3 {
        ui.set_right_drawer_open(false);
    }

    let now = Instant::now();
    let chat_open = snap.in_room && ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 3;
    let (unread, toast, clear_toast) = st.party_chat_unread.borrow_mut().sync(
        snap.in_room,
        &snap.room_id,
        &local_id,
        &snap.chat,
        chat_open,
        now,
    );
    if ui.get_party_chat_unread() != unread as i32 {
        ui.set_party_chat_unread(unread as i32);
    }
    if let Some((sender, text)) = toast {
        st.last_top_activity.set(now);
        ui.set_top_osd_visible(true);
        ui.set_party_chat_toast_sender(sender.into());
        ui.set_party_chat_toast_text(text.into());
        ui.set_party_chat_toast_visible(true);
    } else if clear_toast && ui.get_party_chat_toast_visible() {
        ui.set_party_chat_toast_visible(false);
    }

    if !chat_model_matches(&st.party_chat_model, &snap.chat) {
        st.party_chat_model.set_vec(
            snap.chat
                .into_iter()
                .map(|m| PartyChatItem {
                    sender: m.sender_name.into(),
                    text: m.text.into(),
                    is_system: m.is_system,
                })
                .collect::<Vec<_>>(),
        );
    }
}

pub(super) fn format_debug_telemetry(ui: &MainWindow, st: &AppState) -> (String, String, String) {
    let win = ui.window();
    let size = win.size();
    let scale = win.scale_factor();
    let nav_name = match ui.get_active_nav() {
        0 => "Player",
        1 => "Library",
        2 => "Home",
        _ => "Unknown",
    };
    let window_info = format!(
        "Size: {}x{} (DPI {:.2}x)\nFlags: fs={} max={} mini={} pin={}\nView: {} | OSD: top={} dock={} | Uptime: {:.0}s",
        size.width,
        size.height,
        scale,
        ui.get_is_fullscreen(),
        ui.get_is_maximized(),
        ui.get_is_mini(),
        ui.get_is_pinned(),
        nav_name,
        ui.get_top_osd_visible(),
        ui.get_dock_osd_visible(),
        st.log_buffer.uptime_sec(),
    );

    let player_info = if let Ok(p) = st.player.try_lock() {
        let m = p.metrics();
        let q = p.quality_info();
        let sig = crate::audio_bridge::build_live_signal_path(&p, st.current_audio_bit_depth.get());
        let stages = sig
            .stages
            .iter()
            .map(|s| format!("{}: {}", s.label, s.detail))
            .collect::<Vec<_>>()
            .join(" -> ");
        let state_label = if !ui.get_has_video() {
            "Idle"
        } else if ui.get_is_stopped() {
            "Stopped"
        } else if m.paused {
            "Paused"
        } else {
            "Playing"
        };
        format!(
            "Backend: {}\nState: {} | {} / {} | Cache {:.2}s | Vol {:.0}% (mute={})\nStream: {} {} {}\nPath: {} [{}]",
            p.backend_info(),
            state_label,
            format_time(m.position),
            format_time(m.duration),
            m.demuxer_cache_duration,
            m.volume,
            m.muted,
            if q.badge.is_empty() { "-" } else { &q.badge },
            q.line1,
            q.line2,
            sig.summary,
            stages,
        )
    } else {
        "Player lock busy".into()
    };

    let modules_info = if let Ok(mgr) = st.manager.try_lock() {
        let mods: Vec<String> = mgr
            .list()
            .into_iter()
            .map(|(m, on)| format!("{}={}", m.id, if on { "ON" } else { "OFF" }))
            .collect();
        let snap = st.party_store.snapshot();
        let ws = st.party_transport.status();
        let route = current_route_label(st);
        let ice_cnt = st.active_ice_servers.borrow().len();
        let party_p2p = st.party_mesh.connected_peers();
        let net_line = if snap.in_room {
            let rtt_str = snap
                .worst_rtt_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "-".into());
            format!(
                "Room {} | WSS {}/{} | PartyP2P: {party_p2p} | Peers: {} | RTT: {} ({route}) | ICE: {ice_cnt}",
                snap.room_id,
                ws.connected_brokers,
                ws.total_brokers,
                snap.peers.len(),
                rtt_str
            )
        } else {
            format!("idle (ICE: {ice_cnt})")
        };
        let v = st.voice_store.snapshot();
        let voice_state = if v.loopback {
            "loopback"
        } else if v.active {
            "active"
        } else {
            "idle"
        };
        let p2p_state = match st.stream_mesh.role() {
            MeshRole::Host => format!(
                "Host ({}, viewers={})",
                st.stream_mesh.codec_label(),
                st.stream_mesh.connected_peers()
            ),
            MeshRole::Guest => format!("Guest (peers={})", st.stream_mesh.connected_peers()),
            MeshRole::Idle => "idle".into(),
        };
        let web_snap = st.web_store.snapshot();
        let ab = st.web_store.adblock().stats();
        let web_state = match web_snap.active_url.as_deref() {
            Some(u) => format!(
                "{} (grabbed={}, {} rules, {} blocked)",
                web_bridge::display_host(u),
                web_snap.video_grabbed,
                ab.rules,
                ab.blocked
            ),
            None => format!(
                "idle ({}, {} rules, {} blocked)",
                ab.active_blocker.as_str(),
                ab.rules,
                ab.blocked
            ),
        };
        let idx = st.library_store.indexer().status();
        let (wave_stats, wave_disk_bytes) = st.audio_assets.borrow().wave_cache_stats();
        let wave_bytes = wave_disk_bytes.max(wave_stats.approx_bytes as u64);
        let idx_cache_bytes = st.library_store.indexer().disk_cache_size_bytes();
        let thumb_stats = st.thumbs.borrow().cache_stats();
        let plug_snaps = st.plugin_manager.snapshots();
        let plug_running = plug_snaps
            .iter()
            .filter(|p| p.status == mod_plugins::PluginStatus::Running)
            .count();
        format!(
                    "Version: v{}\nModules: {}\nPlugins: {plug_running}/{} running\nIndex: {} files ({} folders, {}ms, scan={})\nCache: waves={} ({}) | thumbs={} ({}, gpu {}/{}) | index={}\nNet: {net_line} | Voice: {voice_state} (RNNoise={}, Duck={}) | P2P: {p2p_state}\nWeb: {web_state}",
                    super::updates::APP_VERSION,
                    if mods.is_empty() {
                        "none".into()
                    } else {
                        mods.join(", ")
                    },
            plug_snaps.len(),
            idx.total_files,
            idx.folders.len(),
            idx.last_scan_ms,
            idx.scanning,
            wave_stats.entries,
            format_bytes(wave_bytes),
            thumb_stats.entries,
            format_bytes(thumb_stats.disk_bytes),
            thumb_stats.gpu_loaded,
            thumb_stats.gpu_limit,
            format_bytes(idx_cache_bytes),
            v.dsp.rnnoise_enabled,
            v.dsp.ducking_enabled,
        )
    } else {
        "ModuleManager lock busy".into()
    };

    (window_info, player_info, modules_info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_rows(n: usize) -> Vec<VirtualLibraryRow> {
        (0..n)
            .map(|i| VirtualLibraryRow {
                path: format!("track_{i}.flac"),
                path_key: format!("track_{i}.flac"),
                title: format!("Track {i}"),
                subtitle: String::new(),
                meta: String::new(),
                ext: "FLAC".into(),
                is_audio: true,
                in_queue: false,
                active: false,
                color_idx: (i % 6) as i32,
            })
            .collect()
    }

    #[test]
    fn virtual_window_scales_from_empty_to_huge_libraries() {
        assert_eq!(compute_virtual_window(0, 0, 0), (0, 0));
        assert_eq!(compute_virtual_window(0, 12, 12), (0, 12));

        let (s, e) = compute_virtual_window(50_000, 50_040, 200_000);
        assert_eq!(s, 50_000 - VIRTUAL_OVERSCAN);
        assert_eq!(e, 50_040 + VIRTUAL_OVERSCAN);

        let (tail_s, tail_e) = compute_virtual_window(199_980, 200_000, 200_000);
        assert_eq!(tail_s, 199_980 - VIRTUAL_OVERSCAN);
        assert_eq!(tail_e, 200_000);
    }

    #[test]
    fn virtual_window_hysteresis_avoids_churn_and_catches_jumps() {
        let (ws, we) = compute_virtual_window(0, 36, 5_000);
        let mut vs = LibraryVirtualState {
            rows: dummy_rows(5_000),
            window_offset: ws,
            window_len: we - ws,
            ..Default::default()
        };

        // Мелкое смещение внутри окна не перестраивает пул
        assert!(!vs.needs_window_shift(6, 42));
        // Подход к нижней границе вызывает сдвиг
        assert!(vs.needs_window_shift(30, we));
        // Резкий прыжок бегунком в середину и обратно в ноль
        assert!(vs.needs_window_shift(2_500, 2_536));

        vs.window_offset = 2_464;
        vs.window_len = 108;
        assert!(vs.needs_window_shift(0, 36));
    }

    #[test]
    fn chat_unread_tracks_remote_messages_reactions_and_expiry() {
        let mk = |id: u64, sender_id: &str, sender_name: &str, text: &str, is_system: bool| {
            ChatMessage {
                id,
                sender_id: sender_id.into(),
                sender_name: sender_name.into(),
                text: text.into(),
                timestamp_ms: 0,
                is_system,
            }
        };
        let mut st = ChatUnreadState::default();
        let t0 = Instant::now();

        let mut log = vec![mk(1, "system", "OPVS", "Room created", true)];
        assert_eq!(
            st.sync(true, "OPVS-1", "me", &log, false, t0),
            (0, None, true)
        );

        // Системное сообщение и собственное сообщение не дают непрочитанных
        log.push(mk(2, "system", "OPVS", "Bob joined", true));
        log.push(mk(3, "me", "Me", "hi", false));
        assert_eq!(
            st.sync(true, "OPVS-1", "me", &log, false, t0),
            (0, None, false)
        );

        // Чужое сообщение увеличивает счётчик и поднимает тост
        log.push(mk(4, "bob", "Bob", "go watch", false));
        assert_eq!(
            st.sync(true, "OPVS-1", "me", &log, false, t0),
            (1, Some(("Bob".into(), "go watch".into())), false)
        );
        // Повторный прогон не дублирует счётчик и тост
        assert_eq!(
            st.sync(true, "OPVS-1", "me", &log, false, t0),
            (1, None, false)
        );

        // Реакция тоже считается
        log.push(mk(5, "system", "Реакция", "Bob: [ОГОНЬ]", true));
        assert_eq!(
            st.sync(true, "OPVS-1", "me", &log, false, t0),
            (2, Some(("Реакция".into(), "Bob: [ОГОНЬ]".into())), false)
        );

        // Тост гаснет по TTL, счётчик остаётся
        assert!(!st.poll_toast_expired(t0 + Duration::from_millis(CHAT_TOAST_TTL_MS - 100)));
        assert!(st.poll_toast_expired(t0 + Duration::from_millis(CHAT_TOAST_TTL_MS)));

        // Открытие чата сбрасывает счётчик
        assert_eq!(
            st.sync(true, "OPVS-1", "me", &log, true, t0),
            (0, None, false)
        );

        // Выход из комнаты полностью очищает состояние
        assert_eq!(st.sync(false, "", "", &[], false, t0), (0, None, true));
    }
}
