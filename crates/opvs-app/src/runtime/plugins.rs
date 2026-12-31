use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use mod_library::indexer::path_key;
use mod_plugins::{
    PluginAction, PluginPillState, PluginSettingKind, PluginSettingState, PluginSnapshot,
    PluginStatus, PluginTaskState,
};
use opvs_ui::{
    MainWindow, PluginItem, PluginPillMenuRow, PluginSettingItem, PluginSettingOptionItem,
    PluginsState,
};
use serde_json::{json, Value as JsonValue};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::{info, warn};

use super::net_handlers::open_direct_stream;
use super::playlist::sync_playlist_ui;
use super::search::{open_omnibox_with_query, sync_omnibox_pill};
use super::ui_sync::persist_app_config_now;
use crate::{has_ext, web_bridge, win_drop, AppState, AUDIO_EXTS};

const TASK_DONE_AUTOCLEAR_SECS: u64 = 4;
const TASK_ERROR_AUTOCLEAR_SECS: u64 = 5;

fn format_permissions(snap: &PluginSnapshot) -> String {
    if snap.permissions.is_empty() {
        return String::new();
    }
    snap.permissions
        .iter()
        .map(|p| p.badge())
        .collect::<Vec<_>>()
        .join(" • ")
}

fn format_providers(snap: &PluginSnapshot, is_en: bool) -> String {
    if snap.registered_providers.is_empty() {
        return String::new();
    }
    let prefix = if is_en { "Omnibox" } else { "Омнибокс" };
    format!("{prefix}: {}", snap.registered_providers.join(", "))
}

fn snapshot_to_ui_item(snap: &PluginSnapshot, is_en: bool) -> PluginItem {
    let can_toggle = !snap.id.starts_with("invalid:") && !snap.id.starts_with("duplicate:");
    PluginItem {
        id: snap.id.clone().into(),
        name: snap.display_name(is_en).into(),
        version: snap.version.clone().into(),
        author: snap.author.clone().into(),
        description: snap.display_description(is_en).into(),
        status: snap.status.as_str().into(),
        enabled: snap.enabled,
        can_toggle,
        has_settings: snap.has_settings(),
        permissions_label: format_permissions(snap).into(),
        providers_label: format_providers(snap, is_en).into(),
        last_error: snap.last_error.clone().unwrap_or_default().into(),
    }
}

fn mask_secret(raw: &str) -> String {
    let chars: Vec<char> = raw.trim().chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{head}••••{tail}")
}

fn option_matches_value(opt_value: &str, current_value: &str) -> bool {
    let a = opt_value.trim().trim_end_matches('/');
    let b = current_value.trim().trim_end_matches('/');
    a.eq_ignore_ascii_case(b)
}

fn setting_state_to_ui_item(state: &PluginSettingState, is_en: bool) -> PluginSettingItem {
    let spec = &state.spec;
    let is_secret = spec.kind == PluginSettingKind::Secret;

    let options: Vec<PluginSettingOptionItem> = spec
        .options
        .iter()
        .map(|opt| PluginSettingOptionItem {
            value: opt.value.clone().into(),
            label: opt.display_label(is_en).into(),
            active: option_matches_value(&opt.value, &state.text_value),
        })
        .collect();

    let (text_value, secret_hint) = if is_secret {
        (
            String::new(),
            if state.is_set {
                mask_secret(&state.text_value)
            } else {
                String::new()
            },
        )
    } else {
        (state.text_value.clone(), String::new())
    };

    PluginSettingItem {
        key: spec.key.clone().into(),
        kind: spec.kind.as_str().into(),
        label: spec.display_label(is_en).into(),
        description: spec.display_description(is_en).into(),
        placeholder: spec.display_placeholder(is_en).into(),
        text_value: text_value.into(),
        secret_hint: secret_hint.into(),
        bool_value: state.bool_value,
        is_set: state.is_set,
        danger: spec.danger,
        options: ModelRc::from(Rc::new(VecModel::from(options))),
    }
}

fn setting_items_equal(a: &PluginSettingItem, b: &PluginSettingItem) -> bool {
    if a.key != b.key
        || a.kind != b.kind
        || a.label != b.label
        || a.description != b.description
        || a.placeholder != b.placeholder
        || a.text_value != b.text_value
        || a.secret_hint != b.secret_hint
        || a.bool_value != b.bool_value
        || a.is_set != b.is_set
        || a.danger != b.danger
    {
        return false;
    }
    let count = a.options.row_count();
    if count != b.options.row_count() {
        return false;
    }
    (0..count).all(|i| a.options.row_data(i) == b.options.row_data(i))
}

fn sync_active_plugin_settings(ui: &MainWindow, st: &AppState, bump_sync_seq: bool) {
    let ps = ui.global::<PluginsState>();
    let expanded_id = ps.get_expanded_plugin_id().to_string();
    if expanded_id.is_empty() {
        if st.plugin_settings_model.row_count() > 0 {
            st.plugin_settings_model.set_vec(Vec::new());
        }
        return;
    }

    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let next: Vec<PluginSettingItem> = match st.plugin_manager.plugin_settings(&expanded_id) {
        Ok(list) if !list.is_empty() => list
            .iter()
            .map(|s| setting_state_to_ui_item(s, is_en))
            .collect(),
        _ => {
            ps.set_expanded_plugin_id("".into());
            if st.plugin_settings_model.row_count() > 0 {
                st.plugin_settings_model.set_vec(Vec::new());
            }
            return;
        }
    };

    let model = &st.plugin_settings_model;
    let changed = model.row_count() != next.len()
        || !(0..next.len()).all(|i| {
            model
                .row_data(i)
                .is_some_and(|cur| setting_items_equal(&cur, &next[i]))
        });
    if changed {
        model.set_vec(next);
    }
    if bump_sync_seq {
        ps.set_settings_sync_seq(ps.get_settings_sync_seq().wrapping_add(1));
    }
}

pub(super) fn sync_plugins_ui(ui: &MainWindow, st: &AppState) {
    let snaps = st.plugin_manager.snapshots();
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let running_count = snaps
        .iter()
        .filter(|s| s.status == PluginStatus::Running)
        .count();

    let next: Vec<PluginItem> = snaps
        .iter()
        .map(|s| snapshot_to_ui_item(s, is_en))
        .collect();

    let ps = ui.global::<PluginsState>();
    if ps.get_running_count() != running_count as i32 {
        ps.set_running_count(running_count as i32);
    }

    let model = &st.plugins_model;
    if model.row_count() != next.len()
        || !(0..next.len()).all(|i| model.row_data(i).as_ref() == Some(&next[i]))
    {
        model.set_vec(next);
    }

    sync_active_plugin_settings(ui, st, false);
}

/// Отправляет активным плагинам актуальный список видео-файлов текущего плейлиста
/// для расчёта отметок `seen / unseen`.
pub(super) fn notify_plugins_playlist_updated(st: &AppState, force: bool) {
    let video_uris: Vec<String> = if st.active_cue.borrow().is_some() {
        Vec::new()
    } else {
        let (_, queue, _) = st.library_store.snapshot();
        queue
            .into_iter()
            .filter(|e| !has_ext(Path::new(&e.path), AUDIO_EXTS))
            .map(|e| e.path)
            .collect()
    };

    {
        let mut prev = st.last_plugin_playlist_uris.borrow_mut();
        if !force && *prev == video_uris {
            return;
        }
        *prev = video_uris.clone();
    }

    st.plugin_manager
        .emit_custom_event("playlist_updated", json!({ "uris": video_uris }));
}

/// Возвращает нормализованное множество просмотренных путей, если активен плагин-трекер.
pub(super) fn watched_snapshot(st: &AppState) -> Option<HashSet<String>> {
    let guard = st.active_plugin_watched.borrow();
    let state = guard.as_ref()?;
    let keys: HashSet<String> = state.watched_uris.iter().map(|u| path_key(u)).collect();
    Some(keys)
}

/// Переключает статус просмотра (`seen / unseen`) для строки плейлиста через активный плагин.
pub(super) fn toggle_playlist_watched(ui: &MainWindow, st: &AppState, uri: &str) {
    let target = {
        let guard = st.active_plugin_watched.borrow();
        guard
            .as_ref()
            .filter(|w| !w.toggle_command.is_empty())
            .map(|w| (w.plugin_id.clone(), w.toggle_command.clone()))
    };
    let Some((plugin_id, cmd)) = target else {
        return;
    };
    if let Err(err) = st.plugin_manager.invoke_command(&plugin_id, &cmd, uri) {
        warn!(
            plugin = %plugin_id,
            command = %cmd,
            "Ошибка переключения статуса просмотра: {err}"
        );
        ui.set_status_text(format!("[{plugin_id}] {err}").into());
    }
}

fn apply_pill_to_ui(ui: &MainWindow, st: &AppState, pill: Option<&PluginPillState>) {
    let ps = ui.global::<PluginsState>();
    match pill {
        Some(p) => {
            let rows: Vec<PluginPillMenuRow> = p
                .menu
                .iter()
                .enumerate()
                .map(|(idx, m)| PluginPillMenuRow {
                    index: idx as i32,
                    label: m.label.clone().into(),
                    checked: m.checked,
                    enabled: m.enabled && !m.command.is_empty(),
                    separator: m.separator,
                })
                .collect();
            st.pill_menu_model.set_vec(rows);
            ps.set_pill_label(p.label.clone().into());
            ps.set_pill_icon(p.icon.clone().into());
            ps.set_pill_active(p.active);
            ps.set_pill_visible(true);
            if p.menu.is_empty() && ps.get_pill_menu_open() {
                ps.set_pill_menu_open(false);
            }
        }
        None => {
            ps.set_pill_menu_open(false);
            ps.set_pill_visible(false);
            ps.set_pill_active(false);
            st.pill_menu_model.set_vec(Vec::new());
        }
    }
}

fn invoke_pill_menu_index(ui: &MainWindow, st: &AppState, idx: usize) {
    let Some(pill) = st.active_plugin_pill.borrow().clone() else {
        return;
    };
    let Some(item) = pill.menu.get(idx) else {
        return;
    };
    if item.command.is_empty() {
        return;
    }
    if let Err(err) = st
        .plugin_manager
        .invoke_command(&pill.plugin_id, &item.command, &item.arg)
    {
        warn!(
            plugin = %pill.plugin_id,
            command = %item.command,
            "Ошибка команды из меню пилюли: {err}"
        );
        ui.set_status_text(format!("[{}] {err}", pill.plugin_id).into());
    }
}

fn apply_task_to_ui(ui: &MainWindow, st: &AppState, task: Option<&PluginTaskState>) {
    let was_visible = ui.get_plugin_task_visible();
    match task {
        Some(t) => {
            ui.set_plugin_task_plugin_id(t.plugin_id.clone().into());
            ui.set_plugin_task_title(t.title.clone().into());
            ui.set_plugin_task_detail(t.detail.clone().into());
            ui.set_plugin_task_progress(t.progress);
            ui.set_plugin_task_status(t.status.clone().into());
            ui.set_plugin_task_can_cancel(t.can_cancel);
            ui.set_plugin_task_has_result(t.result_path.is_some());
            ui.set_plugin_task_visible(true);
        }
        None => {
            ui.set_plugin_task_visible(false);
            ui.set_plugin_task_can_cancel(false);
            ui.set_plugin_task_has_result(false);
        }
    }

    if was_visible != ui.get_plugin_task_visible() {
        web_bridge::sync_web_layout(ui, st);
    }
}

fn compute_task_expiry(task: &PluginTaskState, now: Instant) -> Option<Instant> {
    if task.result_path.is_some() {
        return None;
    }
    match task.status.as_str() {
        "done" | "cancelled" => Some(now + Duration::from_secs(TASK_DONE_AUTOCLEAR_SECS)),
        "error" => Some(now + Duration::from_secs(TASK_ERROR_AUTOCLEAR_SECS)),
        _ => None,
    }
}

fn update_enabled_list(st: &AppState, plugin_id: &str, enabled: bool) {
    let key = plugin_id.trim().to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    let mut list = st.enabled_plugins.borrow_mut();
    if enabled {
        if !list.iter().any(|id| id.eq_ignore_ascii_case(&key)) {
            list.push(key);
        }
    } else {
        list.retain(|id| !id.eq_ignore_ascii_case(&key));
    }
}

fn is_network_stream_uri(uri: &str) -> bool {
    let low = uri.trim().to_ascii_lowercase();
    low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("rtsp://")
        || low.starts_with("rtmp://")
}

fn open_folder_in_explorer(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer").arg(path).spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

fn reveal_path_in_explorer(path: &Path) -> std::io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        if path.is_dir() {
            std::process::Command::new("explorer").arg(path).spawn()?;
            return Ok(true);
        }
        if path.is_file() {
            let clean = path.to_string_lossy().replace('"', "");
            std::process::Command::new("explorer")
                .raw_arg(format!("/select,\"{clean}\""))
                .spawn()?;
            return Ok(true);
        }
        if let Some(parent) = path.parent().filter(|p| p.exists()) {
            std::process::Command::new("explorer").arg(parent).spawn()?;
            return Ok(false);
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "path does not exist",
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(true)
    }
}

fn apply_setting_value(ui: &MainWindow, st: &AppState, plugin_id: &str, key: &str, val: JsonValue) {
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    match st.plugin_manager.set_plugin_setting(plugin_id, key, val) {
        Ok(saved) => {
            sync_active_plugin_settings(ui, st, true);
            let lbl = saved.spec.display_label(is_en);
            let msg = if is_en {
                format!("[{plugin_id}] Saved: {lbl}")
            } else {
                format!("[{plugin_id}] Сохранено: {lbl}")
            };
            ui.set_status_text(msg.into());
        }
        Err(err) => {
            warn!(plugin = %plugin_id, setting = %key, "Ошибка сохранения настройки: {err}");
            ui.set_status_text(format!("[{plugin_id}] {err}").into());
        }
    }
}

pub(super) fn bind_plugin_handlers(ui: &MainWindow, st: &AppState) {
    // 1. Пилюля активного плагина и секция плагинов в MainWindow (PluginsState)
    let ps = ui.global::<PluginsState>();
    ps.set_plugins(ModelRc::from(st.plugins_model.clone()));
    ps.set_active_settings(ModelRc::from(st.plugin_settings_model.clone()));

    // ЛКМ по пилюле в PlayerBar: неблокирующая Slint-карточка меню (OpenGL-видео не замирает)
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_pill_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let has_menu = st
                .active_plugin_pill
                .borrow()
                .as_ref()
                .is_some_and(|p| !p.menu.is_empty());
            if !has_menu {
                return;
            }
            let ps = ui.global::<PluginsState>();
            let next = !ps.get_pill_menu_open();
            if next {
                ui.set_signal_path_open(false);
                st.last_dock_activity.set(Instant::now());
            }
            ps.set_pill_menu_open(next);
        });
    }

    // Выбор пункта в неблокирующей Slint-карточке пилюли
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_pill_menu_invoke(move |idx| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.global::<PluginsState>().set_pill_menu_open(false);
            if idx >= 0 {
                invoke_pill_menu_index(&ui, &st, idx as usize);
            }
        });
    }

    // ЛКМ по пилюле в TopBar (режим WebView2): нативное Win32-меню поверх WebView2 без фриза сайта
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_pill_web_clicked(move || {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                ui.global::<PluginsState>().set_pill_menu_open(false);
                let Some(pill) = st.active_plugin_pill.borrow().clone() else {
                    return;
                };
                if pill.menu.is_empty() {
                    return;
                }
                let items: Vec<win_drop::PopupMenuItem> = pill
                    .menu
                    .iter()
                    .enumerate()
                    .map(|(idx, m)| {
                        if m.separator {
                            win_drop::PopupMenuItem::Separator
                        } else {
                            win_drop::PopupMenuItem::Action {
                                id: (idx + 1) as _,
                                label: m.label.clone(),
                                checked: m.checked,
                                enabled: m.enabled && !m.command.is_empty(),
                            }
                        }
                    })
                    .collect();

                if let Some(chosen_id) = win_drop::show_popup_menu_for_title(None, &items) {
                    let idx = (chosen_id as usize).saturating_sub(1);
                    if let Some(ui) = ui_weak.upgrade() {
                        invoke_pill_menu_index(&ui, &st, idx);
                    }
                }
            });
        });
    }

    // 2. Секция плагинов и их настроек в SettingsDrawer (MainWindow)
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_plugin_toggle(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id_str = id.to_string();
            let cur_enabled = st
                .plugin_manager
                .snapshots()
                .into_iter()
                .find(|s| s.id == id_str)
                .map(|s| s.enabled)
                .unwrap_or(false);
            let next_enabled = !cur_enabled;
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");

            match st.plugin_manager.set_plugin_enabled(&id_str, next_enabled) {
                Ok(snap) => {
                    update_enabled_list(&st, &snap.id, snap.enabled);
                    persist_app_config_now(&st);
                    sync_plugins_ui(&ui, &st);
                    sync_omnibox_pill(&ui, &st);
                    if snap.enabled {
                        notify_plugins_playlist_updated(&st, true);
                    }

                    let display = snap.display_name(is_en);
                    if let Some(err) = &snap.last_error {
                        ui.set_status_text(format!("{display}: {err}").into());
                    } else if is_en {
                        let state_lbl = if snap.enabled { "enabled" } else { "disabled" };
                        ui.set_status_text(format!("Plugin {display} {state_lbl}").into());
                    } else {
                        let state_lbl = if snap.enabled {
                            "включён"
                        } else {
                            "выключен"
                        };
                        ui.set_status_text(format!("Плагин «{display}» {state_lbl}").into());
                    }
                }
                Err(err) => {
                    warn!(plugin = %id_str, "Ошибка переключения плагина: {err}");
                    let prefix = if is_en { "Plugin" } else { "Плагин" };
                    ui.set_status_text(format!("{prefix}: {err}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_plugin_reload(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id_str = id.to_string();
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");

            match st.plugin_manager.reload_plugin(&id_str) {
                Ok(snap) => {
                    sync_plugins_ui(&ui, &st);
                    sync_active_plugin_settings(&ui, &st, true);
                    sync_omnibox_pill(&ui, &st);
                    if snap.enabled {
                        notify_plugins_playlist_updated(&st, true);
                    }

                    let display = snap.display_name(is_en);
                    if let Some(err) = &snap.last_error {
                        ui.set_status_text(format!("{display}: {err}").into());
                    } else if is_en {
                        ui.set_status_text(format!("Plugin reloaded: {display}").into());
                    } else {
                        ui.set_status_text(format!("Плагин перезагружен: {display}").into());
                    }
                }
                Err(err) => {
                    warn!(plugin = %id_str, "Ошибка перезагрузки плагина: {err}");
                    let prefix = if is_en { "Plugin" } else { "Плагин" };
                    ui.set_status_text(format!("{prefix}: {err}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_plugins_rescan(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let _ = st.plugin_manager.ensure_plugins_dir();
            let enabled = st.enabled_plugins.borrow().clone();
            let snaps = st.plugin_manager.rescan_and_sync(&enabled);
            let running = snaps
                .iter()
                .filter(|s| s.status == PluginStatus::Running)
                .count();
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");

            sync_plugins_ui(&ui, &st);
            sync_active_plugin_settings(&ui, &st, true);
            sync_omnibox_pill(&ui, &st);
            if running > 0 {
                notify_plugins_playlist_updated(&st, true);
            }

            let msg = if is_en {
                format!("Plugins: {} found, {running} active", snaps.len())
            } else {
                format!("Плагины: найдено {}, активно {running}", snaps.len())
            };
            ui.set_status_text(msg.into());
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_plugins_open_dir(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            match st.plugin_manager.ensure_plugins_dir() {
                Ok(dir) => {
                    if let Err(err) = open_folder_in_explorer(&dir) {
                        warn!(path = %dir.display(), "Не удалось открыть папку plugins/: {err}");
                        ui.set_status_text(format!("plugins/: {err}").into());
                    }
                }
                Err(err) => {
                    warn!("Не удалось создать папку plugins/: {err}");
                    ui.set_status_text(format!("plugins/: {err}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_toggle_plugin_settings(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id_str = id.to_string();
            let ps = ui.global::<PluginsState>();
            if ps.get_expanded_plugin_id().as_str() == id_str {
                ps.set_expanded_plugin_id("".into());
                st.plugin_settings_model.set_vec(Vec::new());
            } else {
                ps.set_expanded_plugin_id(id_str.into());
                sync_active_plugin_settings(&ui, &st, true);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_set_setting_bool(move |plugin_id, key, val| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_setting_value(
                &ui,
                &st,
                plugin_id.as_str(),
                key.as_str(),
                JsonValue::Bool(val),
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_set_setting_text(move |plugin_id, key, val| {
            let Some(ui) = ui_weak.upgrade() else { return };
            apply_setting_value(
                &ui,
                &st,
                plugin_id.as_str(),
                key.as_str(),
                JsonValue::String(val.to_string()),
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_paste_setting_text(move |plugin_id, key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let clip = arboard::Clipboard::new()
                .ok()
                .and_then(|mut cb| cb.get_text().ok())
                .map(|t| t.trim().to_string())
                .unwrap_or_default();
            if clip.is_empty() {
                ui.set_status_text(
                    if is_en {
                        "Clipboard is empty"
                    } else {
                        "Буфер обмена пуст"
                    }
                    .into(),
                );
                return;
            }
            apply_setting_value(
                &ui,
                &st,
                plugin_id.as_str(),
                key.as_str(),
                JsonValue::String(clip),
            );
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_pick_setting_folder(move |plugin_id, key| {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            let plugin_id = plugin_id.to_string();
            let key = key.to_string();
            crate::defer_ui(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Ok(settings) = st.plugin_manager.plugin_settings(&plugin_id) {
                    if let Some(cur) = settings.into_iter().find(|s| s.spec.key == key) {
                        let p = Path::new(&cur.text_value);
                        if !cur.text_value.is_empty() && p.is_dir() {
                            dialog = dialog.set_directory(p);
                        }
                    }
                }
                if let Some(picked) = dialog.pick_folder() {
                    if let Some(ui) = ui_weak.upgrade() {
                        let path_str = picked.to_string_lossy().into_owned();
                        apply_setting_value(
                            &ui,
                            &st,
                            &plugin_id,
                            &key,
                            JsonValue::String(path_str),
                        );
                    }
                }
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_reset_setting(move |plugin_id, key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            match st
                .plugin_manager
                .reset_plugin_setting(plugin_id.as_str(), key.as_str())
            {
                Ok(reset) => {
                    sync_active_plugin_settings(&ui, &st, true);
                    let lbl = reset.spec.display_label(is_en);
                    let msg = if is_en {
                        format!("[{plugin_id}] Reset: {lbl}")
                    } else {
                        format!("[{plugin_id}] Сброшено: {lbl}")
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => {
                    warn!(plugin = %plugin_id, setting = %key, "Ошибка сброса настройки: {err}");
                    ui.set_status_text(format!("[{plugin_id}] {err}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ps.on_trigger_setting_action(move |plugin_id, key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Err(err) = st
                .plugin_manager
                .trigger_plugin_action(plugin_id.as_str(), key.as_str())
            {
                warn!(plugin = %plugin_id, action = %key, "Ошибка запуска действия плагина: {err}");
                ui.set_status_text(format!("[{plugin_id}] {err}").into());
            }
        });
    }

    // 3. Полоска фоновых задач (MainWindow)
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_plugin_task_cancel(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let updated = {
                let mut slot = st.active_plugin_task.borrow_mut();
                if let Some(task) = slot.as_mut() {
                    st.plugin_manager.cancel_task(&task.plugin_id);
                    task.can_cancel = false;
                    task.detail = if is_en {
                        "Cancelling...".into()
                    } else {
                        "Отмена...".into()
                    };
                    Some(task.clone())
                } else {
                    None
                }
            };
            if let Some(t) = updated {
                apply_task_to_ui(&ui, &st, Some(&t));
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_plugin_task_open_result(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let result_path = st
                .active_plugin_task
                .borrow()
                .as_ref()
                .and_then(|t| t.result_path.clone());
            let Some(raw) = result_path else { return };
            let path = Path::new(&raw);
            if path.is_file() {
                ui.invoke_play_library_item(raw.into());
            } else if path.is_dir() {
                let _ = open_folder_in_explorer(path);
            } else {
                ui.set_status_text(if is_en {
                    "File not found on disk".into()
                } else {
                    "Файл не найден на диске".into()
                });
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_plugin_task_open_folder(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
            let result_path = st
                .active_plugin_task
                .borrow()
                .as_ref()
                .and_then(|t| t.result_path.clone());
            let Some(raw) = result_path else { return };
            let path = Path::new(&raw);
            if let Err(err) = reveal_path_in_explorer(path) {
                warn!(path = %path.display(), "Не удалось открыть папку результата: {err}");
                let prefix = if is_en { "Folder" } else { "Папка" };
                ui.set_status_text(format!("{prefix}: {err}").into());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_plugin_task_dismiss(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            *st.active_plugin_task.borrow_mut() = None;
            st.plugin_task_expires_at.set(None);
            apply_task_to_ui(&ui, &st, None);
        });
    }

    sync_plugins_ui(ui, st);
}

/// Исполняет команды, накопленные от активных Luau-плагинов (`player_control`),
/// обновляет пилюлю, отметки `seen/unseen`, полоску задач и автоскрывает завершённые задачи.
pub(super) fn poll_plugin_actions(ui: &MainWindow, st: &AppState) {
    let is_en = st.config_language.borrow().eq_ignore_ascii_case("en");
    let mut dirty_plugin_ids: Vec<String> = Vec::new();
    let mut watched_dirty = false;
    let now = Instant::now();

    for action in st.plugin_manager.drain_actions() {
        match action {
            PluginAction::PlayNative { plugin_id, uri } => {
                info!(plugin = %plugin_id, uri = %uri, "Плагин запросил воспроизведение");
                if is_network_stream_uri(&uri) {
                    open_direct_stream(ui, st, &uri, false);
                } else {
                    ui.invoke_play_library_item(uri.into());
                }
            }
            PluginAction::OpenWeb { plugin_id, url } => {
                info!(plugin = %plugin_id, url = %url, "Плагин запросил открытие веб-страницы");
                web_bridge::open_web_url(ui, st, &url, false);
            }
            PluginAction::OpenOmnibox { plugin_id, query } => {
                info!(plugin = %plugin_id, query = %query, "Плагин открыл Омнибокс");
                open_omnibox_with_query(ui, st, &query);
            }
            PluginAction::TogglePlayPause { plugin_id } => {
                info!(plugin = %plugin_id, "Плагин запросил Play/Pause");
                ui.invoke_toggle_play();
            }
            PluginAction::Toast { plugin_id, message } => {
                info!(plugin = %plugin_id, toast = %message, "Уведомление от плагина");
                ui.set_status_text(format!("[{plugin_id}] {message}").into());
            }
            PluginAction::OpenPath { plugin_id, path } => {
                let p = Path::new(&path);
                match reveal_path_in_explorer(p) {
                    Ok(true) => {}
                    Ok(false) => {
                        let msg = if is_en {
                            format!("[{plugin_id}] Folder is empty — opened parent directory")
                        } else {
                            format!("[{plugin_id}] Папка пока пуста — открыт родительский каталог")
                        };
                        ui.set_status_text(msg.into());
                    }
                    Err(err) => {
                        warn!(plugin = %plugin_id, path = %path, "Ошибка open_path: {err}");
                        ui.set_status_text(format!("[{plugin_id}] {err}").into());
                    }
                }
            }
            PluginAction::TaskUpdate(task) => {
                let should_wake_top = {
                    let prev = st.active_plugin_task.borrow();
                    match prev.as_ref() {
                        None => true,
                        Some(p) => {
                            p.plugin_id != task.plugin_id
                                || p.task_id != task.task_id
                                || p.status != task.status
                        }
                    }
                };
                st.plugin_task_expires_at
                    .set(compute_task_expiry(&task, now));
                *st.active_plugin_task.borrow_mut() = Some(task.clone());
                apply_task_to_ui(ui, st, Some(&task));
                if should_wake_top {
                    st.last_top_activity.set(now);
                }
            }
            PluginAction::TaskClear { plugin_id, task_id } => {
                let should_clear = {
                    let cur = st.active_plugin_task.borrow();
                    match cur.as_ref() {
                        Some(t) if t.plugin_id == plugin_id => {
                            task_id.as_deref().is_none_or(|id| t.task_id == id)
                        }
                        _ => false,
                    }
                };
                if should_clear {
                    *st.active_plugin_task.borrow_mut() = None;
                    st.plugin_task_expires_at.set(None);
                    apply_task_to_ui(ui, st, None);
                }
            }
            PluginAction::PillUpdate(pill) => {
                *st.active_plugin_pill.borrow_mut() = Some(pill.clone());
                apply_pill_to_ui(ui, st, Some(&pill));
            }
            PluginAction::PillClear { plugin_id } => {
                let should_clear = st
                    .active_plugin_pill
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| p.plugin_id == plugin_id);
                if should_clear {
                    *st.active_plugin_pill.borrow_mut() = None;
                    apply_pill_to_ui(ui, st, None);
                }
            }
            PluginAction::WatchedUpdate(watched) => {
                let changed = st.active_plugin_watched.borrow().as_ref() != Some(&watched);
                if changed {
                    *st.active_plugin_watched.borrow_mut() = Some(watched);
                    watched_dirty = true;
                }
            }
            PluginAction::WatchedClear { plugin_id } => {
                let should_clear = st
                    .active_plugin_watched
                    .borrow()
                    .as_ref()
                    .is_some_and(|w| w.plugin_id == plugin_id);
                if should_clear {
                    *st.active_plugin_watched.borrow_mut() = None;
                    watched_dirty = true;
                }
            }
            PluginAction::SettingsDirty { plugin_id } => {
                if !dirty_plugin_ids.contains(&plugin_id) {
                    dirty_plugin_ids.push(plugin_id);
                }
            }
        }
    }

    if watched_dirty {
        sync_playlist_ui(ui, st);
    }

    if st
        .plugin_task_expires_at
        .get()
        .is_some_and(|exp| now >= exp)
    {
        *st.active_plugin_task.borrow_mut() = None;
        st.plugin_task_expires_at.set(None);
        apply_task_to_ui(ui, st, None);
    }

    if !dirty_plugin_ids.is_empty() {
        let expanded = ui
            .global::<PluginsState>()
            .get_expanded_plugin_id()
            .to_string();
        if dirty_plugin_ids.iter().any(|id| id == &expanded) {
            sync_active_plugin_settings(ui, st, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_secrets_and_matches_mirror_presets() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("short"), "••••••••");
        assert_eq!(mask_secret("abcd12345678wxyz"), "abcd••••wxyz");

        assert!(option_matches_value(
            "https://shikimori.io",
            "https://shikimori.io/"
        ));
        assert!(option_matches_value(
            "https://SHIKI.ONE",
            "https://shiki.one"
        ));
        assert!(!option_matches_value(
            "https://shikimori.io",
            "https://shiki.one"
        ));
    }

    #[test]
    fn task_autoclear_only_applies_to_finished_tasks_without_result_file() {
        let now = Instant::now();
        let make = |status: &str, result_path: Option<&str>| PluginTaskState {
            plugin_id: "shikimori".into(),
            task_id: "t1".into(),
            title: "Test".into(),
            detail: "OK".into(),
            progress: 1.0,
            status: status.into(),
            can_cancel: false,
            result_path: result_path.map(str::to_string),
        };

        assert!(compute_task_expiry(&make("running", None), now).is_none());
        assert!(compute_task_expiry(&make("done", Some("C:/dl/video.mp4")), now).is_none());
        assert!(compute_task_expiry(&make("done", None), now).is_some());
        assert!(compute_task_expiry(&make("cancelled", None), now).is_some());
        assert!(compute_task_expiry(&make("error", None), now).is_some());
    }
}
