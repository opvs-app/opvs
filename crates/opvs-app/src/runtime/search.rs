use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use mod_web::normalize_web_url;
use opvs_core::{merge_search_results, MediaAction, MediaItem, MediaKind, SearchEvent};
use opvs_ui::{MainWindow, OmniboxResultItem};
use slint::ComponentHandle;
use tracing::warn;

use super::net_handlers::{is_guest_locked, open_direct_stream, route_and_open_url};
use super::playback::open_media_path;
use crate::{format_time, web_bridge, AppState};

const DEBOUNCE_LOCAL_MS: u64 = 45;
const DEBOUNCE_NETWORK_MS: u64 = 160;
const PROVIDER_TIMEOUT_MS: u64 = 18_000;
const LIMIT_PER_PROVIDER: usize = 16;
const MAX_POPUP_ITEMS: usize = 40;

#[derive(Default)]
pub(crate) struct OmniboxState {
    pub(crate) selected_provider_id: Option<String>,
    pending_query: Option<(String, Instant)>,
    active_request_id: u64,
    last_dispatched_query: String,
    results_by_provider: HashMap<String, Vec<MediaItem>>,
    merged_items: Vec<MediaItem>,
    in_flight: bool,
}

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

fn is_webapp_host_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.contains("open.spotify.com")
        || low.contains("music.youtube.com")
        || low.contains("soundcloud.com")
}

fn is_native_stream_uri(uri: &str) -> bool {
    let low = uri.trim().to_ascii_lowercase();
    low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("rtsp://")
        || low.starts_with("rtmp://")
}

/// Проверяет, выбрана ли в пилюле Омнибокса внешняя/изолированная вкладка плагина (не «Все», не `local`, не `web`).
fn is_custom_provider_selected(st: &AppState, selected: Option<&str>) -> bool {
    let Some(sel_id) = selected else {
        return false;
    };
    if sel_id == "local" || sel_id == "web" {
        return false;
    }
    st.providers
        .active_providers()
        .iter()
        .any(|p| p.id == sel_id)
}

/// Синхронизирует пилюлю и плейсхолдер Омнибокса с активными провайдерами реестра и языком.
pub(crate) fn sync_omnibox_pill(ui: &MainWindow, st: &AppState) {
    let active = st.providers.active_providers();
    let lang = st.config_language.borrow().clone();
    let is_en = lang.eq_ignore_ascii_case("en");

    let mut selected_info = None;
    {
        let mut state = st.omnibox_state.borrow_mut();
        if let Some(ref cur_id) = state.selected_provider_id {
            if let Some(found) = active.iter().find(|p| p.id == *cur_id) {
                selected_info = Some(found.clone());
            } else {
                state.selected_provider_id = None;
            }
        }
    }

    if let Some(info) = selected_info {
        ui.set_omnibox_provider_label(info.localized_name(&lang).into());
        ui.set_omnibox_provider_icon(info.icon_id.as_str().into());
        ui.set_omnibox_provider_active(true);
        let ph = info.localized_placeholder(&lang);
        if ph.is_empty() {
            ui.set_omnibox_placeholder(if is_en {
                "Search...".into()
            } else {
                "Поиск...".into()
            });
        } else {
            ui.set_omnibox_placeholder(ph.into());
        }
    } else {
        ui.set_omnibox_provider_label(if is_en { "All" } else { "Все" }.into());
        ui.set_omnibox_provider_icon("search".into());
        ui.set_omnibox_provider_active(false);
        ui.set_omnibox_placeholder(if is_en {
            "Search or paste URL (YouTube, Netflix, site, stream)...".into()
        } else {
            "Поиск или ссылка (YouTube, Netflix, киносайт, поток)...".into()
        });
    }
}

pub(crate) fn select_omnibox_provider(ui: &MainWindow, st: &AppState, provider_id: Option<&str>) {
    {
        let mut state = st.omnibox_state.borrow_mut();
        state.selected_provider_id = provider_id.map(str::to_string);
    }
    sync_omnibox_pill(ui, st);
    let q = ui.get_search_query().to_string();
    if !q.trim().is_empty() {
        dispatch_search_now(ui, st, &q);
    }
}

pub(crate) fn cycle_omnibox_provider(ui: &MainWindow, st: &AppState) {
    let active = st.providers.active_providers();
    let next_id = {
        let state = st.omnibox_state.borrow();
        match state.selected_provider_id.as_deref() {
            None => active.first().map(|p| p.id.clone()),
            Some(cur) => active
                .iter()
                .position(|p| p.id == cur)
                .and_then(|idx| active.get(idx + 1))
                .map(|p| p.id.clone()),
        }
    };
    select_omnibox_provider(ui, st, next_id.as_deref());
}

pub(crate) fn close_omnibox(ui: &MainWindow, st: &AppState) {
    st.providers.cancel_active();
    {
        let mut state = st.omnibox_state.borrow_mut();
        state.pending_query = None;
        state.in_flight = false;
    }
    ui.set_omnibox_busy(false);
    ui.set_omnibox_open(false);
}

fn compute_debounce(st: &AppState, raw_query: &str) -> Duration {
    let parsed = st.providers.parse_query(raw_query);
    let selected = st.omnibox_state.borrow().selected_provider_id.clone();
    let target = parsed.provider_override.or(selected);
    let active = st.providers.active_providers();
    let only_local = active
        .iter()
        .filter(|p| match target.as_deref() {
            Some(id) => p.id == id,
            None => !p.explicit_only,
        })
        .all(|p| p.is_local);
    if only_local {
        Duration::from_millis(DEBOUNCE_LOCAL_MS)
    } else {
        Duration::from_millis(DEBOUNCE_NETWORK_MS)
    }
}

fn dispatch_search_now(ui: &MainWindow, st: &AppState, raw_query: &str) {
    let trimmed = raw_query.trim().to_string();
    if trimmed.is_empty() {
        close_omnibox(ui, st);
        st.omnibox_model.set_vec(Vec::new());
        return;
    }

    let selected = st.omnibox_state.borrow().selected_provider_id.clone();
    let req_id = st.providers.start_search_bg(
        &trimmed,
        selected.as_deref(),
        LIMIT_PER_PROVIDER,
        Duration::from_millis(PROVIDER_TIMEOUT_MS),
        st.search_tx.clone(),
    );

    {
        let mut state = st.omnibox_state.borrow_mut();
        state.pending_query = None;
        state.active_request_id = req_id;
        state.last_dispatched_query = trimmed;
        state.results_by_provider.clear();
        state.merged_items.clear();
        state.in_flight = true;
    }

    ui.set_room_card_open(false);
    ui.set_omnibox_busy(true);
    ui.set_omnibox_open(true);
    st.last_top_activity.set(Instant::now());
}

pub(super) fn open_omnibox_with_query(ui: &MainWindow, st: &AppState, query: &str) {
    let clean = query.trim();
    if clean.is_empty() {
        return;
    }
    ui.set_search_query(clean.into());
    ui.set_top_osd_visible(true);
    dispatch_search_now(ui, st, clean);
}

fn rebuild_popup_model(st: &AppState) {
    let lang = st.config_language.borrow().clone();
    let provider_meta: HashMap<String, (String, String, bool)> = st
        .providers
        .active_providers()
        .into_iter()
        .map(|p| {
            let name = p.localized_name(&lang).to_string();
            (p.id, (name, p.icon_id, p.is_local))
        })
        .collect();

    let all_items: Vec<MediaItem> = {
        let state = st.omnibox_state.borrow();
        state
            .results_by_provider
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect()
    };

    let merged = merge_search_results(
        all_items,
        |pid| st.providers.provider_priority(pid),
        MAX_POPUP_ITEMS,
    );

    let rows: Vec<OmniboxResultItem> = merged
        .iter()
        .map(|item| {
            let (prov_name, prov_icon, is_local) = provider_meta
                .get(&item.provider_id)
                .cloned()
                .unwrap_or_else(|| (item.provider_id.clone(), "search".into(), false));

            let icon_id = match item.kind {
                MediaKind::Audio => "music".into(),
                MediaKind::Video if is_local => "film".into(),
                _ => prov_icon,
            };

            OmniboxResultItem {
                title: item.title.clone().into(),
                subtitle: item.subtitle.clone().into(),
                badge: item.badge.clone().into(),
                duration: item
                    .duration_sec
                    .map(format_time)
                    .unwrap_or_default()
                    .into(),
                provider_label: prov_name.into(),
                icon_id: icon_id.into(),
                is_local,
            }
        })
        .collect::<Vec<_>>();

    st.omnibox_state.borrow_mut().merged_items = merged;
    st.omnibox_model.set_vec(rows);
}

fn activate_item(ui: &MainWindow, st: &AppState, idx: usize) {
    let item = st.omnibox_state.borrow().merged_items.get(idx).cloned();
    let Some(item) = item else { return };

    close_omnibox(ui, st);

    match item.action {
        MediaAction::PlayNative { uri } => {
            let trimmed = uri.trim();
            let path = Path::new(trimmed);
            if is_native_stream_uri(trimmed) {
                if is_guest_locked(&st.party_store) {
                    ui.set_status_text(
                        if is_en(st) {
                            "Opening links is locked by host"
                        } else {
                            "Запуск ссылок заблокирован хостом"
                        }
                        .into(),
                    );
                } else {
                    open_direct_stream(ui, st, trimmed, true);
                }
            } else if path.exists() {
                open_media_path(path, ui, st);
            } else {
                ui.set_status_text(
                    if is_en(st) {
                        "File not found on disk"
                    } else {
                        "Файл не найден на диске"
                    }
                    .into(),
                );
            }
        }
        MediaAction::OpenWeb { url } => {
            if is_guest_locked(&st.party_store) {
                ui.set_status_text(
                    if is_en(st) {
                        "Opening links is locked by host"
                    } else {
                        "Запуск ссылок заблокирован хостом"
                    }
                    .into(),
                );
            } else {
                let broadcast = !is_webapp_host_url(&url);
                web_bridge::open_web_url(ui, st, &url, broadcast);
            }
        }
        MediaAction::OpenFeed { provider_id, .. } => {
            {
                let mut state = st.omnibox_state.borrow_mut();
                state.selected_provider_id = Some(provider_id.clone());
                state.pending_query = None;
                state.results_by_provider.clear();
                state.merged_items.clear();
            }
            sync_omnibox_pill(ui, st);
            let req_id = st.providers.start_home_feed_bg(
                Some(&provider_id),
                LIMIT_PER_PROVIDER,
                Duration::from_millis(PROVIDER_TIMEOUT_MS),
                st.search_tx.clone(),
            );
            {
                let mut state = st.omnibox_state.borrow_mut();
                state.active_request_id = req_id;
                state.in_flight = true;
            }
            ui.set_omnibox_busy(true);
            ui.set_omnibox_open(true);
        }
        MediaAction::PluginCommand {
            plugin_id,
            command,
            arg,
        } => {
            if let Err(err) = st.plugin_manager.invoke_command(&plugin_id, &command, &arg) {
                warn!(plugin = %plugin_id, command = %command, "Ошибка команды плагина: {err}");
                ui.set_status_text(format!("[{plugin_id}] {err}").into());
            }
        }
    }
}

pub(super) fn bind_omnibox_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_omnibox_cycle_provider(move || {
            if let Some(ui) = ui_weak.upgrade() {
                cycle_omnibox_provider(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_omnibox_close(move || {
            if let Some(ui) = ui_weak.upgrade() {
                close_omnibox(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_omnibox_select_item(move |idx| {
            if idx >= 0 {
                if let Some(ui) = ui_weak.upgrade() {
                    activate_item(&ui, &st, idx as usize);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_search_changed(move |q| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let raw = q.to_string();
            let trimmed = raw.trim();

            if trimmed.is_empty() {
                close_omnibox(&ui, &st);
                st.omnibox_model.set_vec(Vec::new());
                return;
            }

            let delay = compute_debounce(&st, trimmed);
            {
                let mut state = st.omnibox_state.borrow_mut();
                state.pending_query = Some((trimmed.to_string(), Instant::now() + delay));
            }
            ui.set_room_card_open(false);
            ui.set_omnibox_busy(true);
            ui.set_omnibox_open(true);
            st.last_top_activity.set(Instant::now());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_search_submitted(move |q| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let trimmed = q.trim();
            if trimmed.is_empty() {
                close_omnibox(&ui, &st);
                return;
            }

            let parsed = st.providers.parse_query(trimmed);
            let selected = st.omnibox_state.borrow().selected_provider_id.clone();
            let custom_selected = is_custom_provider_selected(&st, selected.as_deref());

            // Явный режим Web без префикса: открываем URL или ищем в активном Web-App
            if parsed.provider_override.is_none() && selected.as_deref() == Some("web") {
                if let Some(url) = normalize_web_url(trimmed) {
                    close_omnibox(&ui, &st);
                    if is_guest_locked(&st.party_store) {
                        ui.set_status_text(
                            if is_en(&st) {
                                "Opening links is locked by host"
                            } else {
                                "Запуск ссылок заблокирован хостом"
                            }
                            .into(),
                        );
                    } else {
                        let broadcast = !is_webapp_host_url(&url);
                        web_bridge::open_web_url(&ui, &st, &url, broadcast);
                    }
                    return;
                }
                if let Some(app) = st.web_store.snapshot().webapp {
                    close_omnibox(&ui, &st);
                    if is_guest_locked(&st.party_store) {
                        ui.set_status_text(
                            if is_en(&st) {
                                "Opening links is locked by host"
                            } else {
                                "Запуск ссылок заблокирован хостом"
                            }
                            .into(),
                        );
                    } else {
                        web_bridge::open_web_url(&ui, &st, &app.search_url(trimmed), false);
                    }
                    return;
                }
            }

            // Прямая ссылка в режиме «Все» / «Локально» запускается сразу по Enter,
            // но при выбранной пилюле плагина (например, «Скачать») отдаётся в сам плагин.
            if parsed.provider_override.is_none()
                && !custom_selected
                && web_bridge::classify_url(trimmed).is_some()
            {
                close_omnibox(&ui, &st);
                route_and_open_url(&ui, &st, trimmed, true);
                return;
            }

            // Если результаты для этого запроса уже в попапе — запускаем первый пункт
            let can_activate_top = {
                let state = st.omnibox_state.borrow();
                state.last_dispatched_query == trimmed && !state.merged_items.is_empty()
            };
            if can_activate_top {
                activate_item(&ui, &st, 0);
            } else {
                dispatch_search_now(&ui, &st, trimmed);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_search_paste(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                Ok(text) => {
                    let clean = text.trim().to_string();
                    ui.set_search_query(clean.clone().into());
                    if clean.is_empty() {
                        close_omnibox(&ui, &st);
                        return;
                    }
                    let parsed = st.providers.parse_query(&clean);
                    let selected = st.omnibox_state.borrow().selected_provider_id.clone();
                    let custom_selected = is_custom_provider_selected(&st, selected.as_deref());

                    if parsed.provider_override.is_none()
                        && !custom_selected
                        && route_and_open_url(&ui, &st, &clean, true)
                    {
                        close_omnibox(&ui, &st);
                    } else {
                        dispatch_search_now(&ui, &st, &clean);
                    }
                }
                Err(err) => {
                    let msg = if is_en(&st) {
                        format!("Clipboard is empty: {err}")
                    } else {
                        format!("Буфер пуст: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
}

/// Вызывается из 35-мс таймера: отрабатывает debounce и инкрементально сливает батчи провайдеров.
pub(super) fn tick_omnibox(ui: &MainWindow, st: &AppState, search_rx: &Receiver<SearchEvent>) {
    let due_query = {
        let mut state = st.omnibox_state.borrow_mut();
        if let Some((_, due_at)) = state.pending_query {
            if Instant::now() >= due_at {
                state.pending_query.take().map(|(q, _)| q)
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(query) = due_query {
        dispatch_search_now(ui, st, &query);
    }

    let mut dirty = false;
    while let Ok(ev) = search_rx.try_recv() {
        let active_id = st.omnibox_state.borrow().active_request_id;
        match ev {
            SearchEvent::ProviderResult {
                request_id,
                provider_id,
                items,
                ..
            } => {
                if request_id != active_id {
                    continue;
                }
                st.omnibox_state
                    .borrow_mut()
                    .results_by_provider
                    .insert(provider_id, items);
                dirty = true;
            }
            SearchEvent::ProviderError {
                request_id,
                provider_id,
                error,
            } => {
                if request_id != active_id {
                    continue;
                }
                ui.set_status_text(format!("[{provider_id}] {error}").into());
            }
            SearchEvent::Completed { request_id } => {
                if request_id != active_id {
                    continue;
                }
                st.omnibox_state.borrow_mut().in_flight = false;
                ui.set_omnibox_busy(false);
            }
        }
    }

    if dirty {
        rebuild_popup_model(st);
    }
}
