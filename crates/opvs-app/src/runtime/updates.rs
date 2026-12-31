use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mod_updater::{
    build_catalog_view, build_download_client, check_github_releases, download_to_file,
    enrich_registry_with_upstreams, fetch_catalog_registry, install_catalog_item,
    load_cached_registry, load_catalog_state, parse_and_validate_registry,
    prepare_downloaded_update, take_last_update_error, uninstall_catalog_item, CatalogFetchOutcome,
    CatalogInstallReport, CatalogItemStatus, CatalogKind, CatalogRegistry, DownloadOptions,
    PreparedUpdate, ReleaseUpdate, UpdateCheckOutcome, DEFAULT_MAX_DOWNLOAD_BYTES,
};
use mod_web::{AdBlockUpdateOutcome, BlockerKind};
use opvs_core::config::{UpdateChannel, UpdatesSettings};
use opvs_core::paths::StorageMode;
use opvs_ui::{CatalogItem, MainWindow, UpdatesState};
use slint::{ComponentHandle, Model, ModelRc};
use tracing::{info, warn};

use super::plugins::sync_plugins_ui;
use super::search::sync_omnibox_pill;
use super::ui_sync::{format_bytes, persist_app_config_now, sync_web_ui};
use crate::{AppState, WebTaskResult};

pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const APP_CHECK_STARTUP_DELAY_SECS: u64 = 15;
const APP_CHECK_ERROR_BACKOFF_SECS: u64 = 60 * 60;
const ADBLOCK_STARTUP_DELAY_SECS: u64 = 25;
const ADBLOCK_ERROR_BACKOFF_SECS: u64 = 30 * 60;
const PROGRESS_EMIT_INTERVAL_MS: u64 = 100;
const DOWNLOAD_READ_TIMEOUT_SECS: u64 = 30;
const DOWNLOAD_MAX_TOTAL_SECS: u64 = 30 * 60;

pub(crate) fn current_unix_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn set_adblock_busy_ui(ui: &MainWindow, busy: bool) {
    ui.global::<UpdatesState>().set_adblock_busy(busy);
}

#[derive(Default)]
pub(crate) struct UpdaterRuntimeState {
    pub(crate) available_release: Option<ReleaseUpdate>,
    pub(crate) prepared_update: Option<PreparedUpdate>,
    pub(crate) app_download_cancel: Option<Arc<AtomicBool>>,
    pub(crate) app_check_busy: bool,
    pub(crate) app_downloading: bool,
    pub(crate) catalog_registry: Option<CatalogRegistry>,
    pub(crate) catalog_loading: bool,
    pub(crate) catalog_busy: bool,
    pub(crate) catalog_active_id: Option<String>,
    pub(crate) catalog_cancel: Option<Arc<AtomicBool>>,
    pub(crate) last_ui_en: Option<bool>,
}

impl UpdaterRuntimeState {
    pub(crate) fn cancel_all(&self) {
        if let Some(flag) = self.app_download_cancel.as_ref() {
            flag.store(true, Ordering::Release);
        }
        if let Some(flag) = self.catalog_cancel.as_ref() {
            flag.store(true, Ordering::Release);
        }
    }
}

pub(crate) enum UpdaterEvent {
    AppCheckFinished {
        result: Result<UpdateCheckOutcome, String>,
        silent: bool,
    },
    AppDownloadProgress {
        downloaded: u64,
        total: Option<u64>,
    },
    AppDownloadFinished {
        result: Result<PreparedUpdate, String>,
    },
    CatalogFetched {
        result: Result<(CatalogFetchOutcome, bool), String>,
    },
    CatalogInstallProgress {
        id: String,
        downloaded: u64,
        total: Option<u64>,
    },
    CatalogInstallFinished {
        id: String,
        result: Result<CatalogInstallReport, String>,
    },
}

/// Планировщик фоновой автопроверки релизов OPVS при запуске.
pub(super) struct AppAutoCheckScheduler {
    ready_at: Instant,
    next_retry_at: Option<Instant>,
    in_flight: bool,
}

impl AppAutoCheckScheduler {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            ready_at: now + Duration::from_secs(APP_CHECK_STARTUP_DELAY_SECS),
            next_retry_at: None,
            in_flight: false,
        }
    }

    pub(super) fn should_trigger(
        &self,
        now: Instant,
        now_epoch_secs: u64,
        updates: &UpdatesSettings,
    ) -> bool {
        if self.in_flight || now < self.ready_at {
            return false;
        }
        if self.next_retry_at.is_some_and(|t| now < t) {
            return false;
        }
        updates.is_app_check_due(now_epoch_secs)
    }

    pub(super) fn mark_started(&mut self) {
        self.in_flight = true;
        self.next_retry_at = None;
    }

    pub(super) fn mark_finished(&mut self, ok: bool, now: Instant) {
        self.in_flight = false;
        self.next_retry_at = if ok {
            None
        } else {
            Some(now + Duration::from_secs(APP_CHECK_ERROR_BACKOFF_SECS))
        };
    }
}

/// Планировщик фонового автообновления фильтров OPVS Shield:
/// - ждёт мягкую паузу после холодного старта (`ADBLOCK_STARTUP_DELAY_SECS`);
/// - не дублирует запуски пока обновление в полёте;
/// - при сетевой ошибке выдерживает паузу `ADBLOCK_ERROR_BACKOFF_SECS` перед повтором.
pub(super) struct AdBlockAutoUpdateScheduler {
    ready_at: Instant,
    next_retry_at: Option<Instant>,
    in_flight: bool,
}

impl AdBlockAutoUpdateScheduler {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            ready_at: now + Duration::from_secs(ADBLOCK_STARTUP_DELAY_SECS),
            next_retry_at: None,
            in_flight: false,
        }
    }

    pub(super) fn should_trigger(
        &self,
        now: Instant,
        now_epoch_secs: u64,
        updates: &UpdatesSettings,
        mod_web_enabled: bool,
        active_blocker: BlockerKind,
    ) -> bool {
        if self.in_flight
            || !mod_web_enabled
            || active_blocker != BlockerKind::Builtin
            || now < self.ready_at
        {
            return false;
        }
        if self.next_retry_at.is_some_and(|t| now < t) {
            return false;
        }
        updates.is_adblock_update_due(now_epoch_secs)
    }

    pub(super) fn mark_started(&mut self) {
        self.in_flight = true;
        self.next_retry_at = None;
    }

    pub(super) fn mark_finished(&mut self, ok: bool, now: Instant) {
        self.in_flight = false;
        self.next_retry_at = if ok {
            None
        } else {
            Some(now + Duration::from_secs(ADBLOCK_ERROR_BACKOFF_SECS))
        };
    }
}

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

/// Переводит типовые ошибки `mod-updater` на английский, когда активен EN-интерфейс.
fn localize_updater_error(raw: &str, en: bool) -> String {
    if !en {
        return raw.to_string();
    }
    let low = raw.to_lowercase();
    if low.contains("превышен лимит запросов github") || low.contains("http 403")
    {
        return "GitHub API rate limit exceeded (HTTP 403), try again later".to_string();
    }
    if low.contains("релизы opvs не найдены") || low.contains("http 404") {
        return "OPVS releases not found (HTTP 404)".to_string();
    }
    if low.contains("отмен") {
        return "Download cancelled".to_string();
    }
    if low.contains("ещё не опубликован") {
        return "Package is not published yet (missing SHA-256)".to_string();
    }
    if low.contains("sha-256 не совпал") || low.contains("проверка sha-256 не пройдена")
    {
        return "SHA-256 checksum mismatch — file rejected".to_string();
    }
    if low.contains("не удалось загрузить каталог") {
        return "Failed to fetch catalog (offline and no local cache)".to_string();
    }
    if low.contains("сервер каталога вернул ошибку") {
        return "Catalog server returned an HTTP error".to_string();
    }
    if low.contains("в режиме разработки (dev)") {
        return "Dev build: automatic update installation is disabled".to_string();
    }
    if low.contains("требует opvs >=") {
        return "This item requires a newer version of OPVS".to_string();
    }
    if low.contains("отсутствует обязательный файл") {
        return "Archive is missing a required manifest file".to_string();
    }
    if low.contains("недопустимый url") {
        return "Invalid download URL (HTTPS required)".to_string();
    }
    if low.contains("ошибка парсинга registry.json") {
        return "Failed to parse catalog registry.json".to_string();
    }
    if low.contains("ошибка runtime") {
        return "Internal updater runtime error".to_string();
    }
    raw.to_string()
}

fn format_dl_progress(downloaded: u64, total: Option<u64>) -> String {
    match total {
        Some(t) if t > 0 => {
            let pct = ((downloaded as f64 / t as f64) * 100.0).clamp(0.0, 100.0);
            format!(
                "{} / {} ({pct:.0}%)",
                format_bytes(downloaded),
                format_bytes(t)
            )
        }
        _ => format_bytes(downloaded),
    }
}

fn progress_fraction(downloaded: u64, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (downloaded as f64 / t as f64).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

fn format_relative_age(last_epoch: u64, now_epoch: u64, en: bool) -> String {
    if last_epoch == 0 {
        return if en {
            "Not checked yet".to_string()
        } else {
            "Ещё не проверялись".to_string()
        };
    }
    let elapsed = now_epoch.saturating_sub(last_epoch);
    if elapsed < 120 {
        if en {
            "Updated just now".to_string()
        } else {
            "Обновлено только что".to_string()
        }
    } else if elapsed < 3600 {
        let mins = elapsed / 60;
        if en {
            format!("Updated {mins} min ago")
        } else {
            format!("Обновлено {mins} мин назад")
        }
    } else if elapsed < 86_400 {
        let hrs = elapsed / 3600;
        if en {
            format!("Updated {hrs} h ago")
        } else {
            format!("Обновлено {hrs} ч назад")
        }
    } else {
        let days = elapsed / 86_400;
        if en {
            format!("Updated {days} d ago")
        } else {
            format!("Обновлено {days} дн. назад")
        }
    }
}

fn format_release_notes_preview(raw: &str) -> String {
    let clean = raw.trim();
    if clean.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for line in clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(5)
    {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        if out.chars().count() >= 300 {
            break;
        }
    }
    if out.chars().count() > 320 {
        let truncated: String = out.chars().take(317).collect();
        format!("{truncated}...")
    } else {
        out
    }
}

fn status_str(status: CatalogItemStatus) -> &'static str {
    match status {
        CatalogItemStatus::NotInstalled => "not_installed",
        CatalogItemStatus::Installed => "installed",
        CatalogItemStatus::UpdateAvailable => "update_available",
        CatalogItemStatus::Incompatible => "incompatible",
    }
}

fn kind_badge(kind: CatalogKind) -> &'static str {
    match kind {
        CatalogKind::Plugin => "PLUGIN",
        CatalogKind::Skin => "SKIN",
        CatalogKind::Binary => "BIN",
    }
}

/// Синхронизирует модель карточек Каталога с активным фильтром и локальным `opvs_catalog_state.json`.
fn sync_catalog_model(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let filter = ui.global::<UpdatesState>().get_catalog_filter();
    let reg_opt = st.updater_state.borrow().catalog_registry.clone();

    let next: Vec<CatalogItem> = match reg_opt {
        Some(reg) => {
            let state = load_catalog_state(&st.paths);
            build_catalog_view(&st.paths, &reg, &state, APP_VERSION)
                .into_iter()
                .filter(|item| match filter {
                    1 => item.entry.kind == CatalogKind::Plugin,
                    2 => item.entry.kind == CatalogKind::Skin,
                    3 => item.entry.kind == CatalogKind::Binary,
                    _ => true,
                })
                .map(|item| {
                    let size_label = if item.entry.size_bytes > 0 {
                        format_bytes(item.entry.size_bytes)
                    } else {
                        String::new()
                    };
                    let installed_version = item
                        .installed
                        .as_ref()
                        .map(|i| i.version.clone())
                        .unwrap_or_default();
                    CatalogItem {
                        id: item.entry.id.clone().into(),
                        kind: item.entry.kind.as_str().into(),
                        kind_badge: kind_badge(item.entry.kind).into(),
                        name: item.entry.display_name(en).into(),
                        version: item.entry.version.clone().into(),
                        installed_version: installed_version.into(),
                        author: item.entry.author.clone().into(),
                        description: item.entry.display_description(en).into(),
                        status: status_str(item.status).into(),
                        missing_deps: item.missing_deps.join(", ").into(),
                        size_label: size_label.into(),
                    }
                })
                .collect()
        }
        None => Vec::new(),
    };

    let model = &st.catalog_model;
    if model.row_count() != next.len()
        || !(0..next.len()).all(|i| model.row_data(i).as_ref() == Some(&next[i]))
    {
        model.set_vec(next);
    }
}

/// Синхронизирует `UpdatesState` в `MainWindow`.
pub(crate) fn sync_updates_ui(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let up_cfg = st.updates_settings.borrow().clone();
    let mut rt = st.updater_state.borrow_mut();
    let lang_changed = rt.last_ui_en.is_some_and(|prev| prev != en);
    rt.last_ui_en = Some(en);

    let has_update = rt.available_release.is_some();
    let ready_to_apply = rt.prepared_update.is_some();
    let avail_ver = rt
        .available_release
        .as_ref()
        .map(|r| r.version.clone())
        .unwrap_or_default();
    let release_title = rt
        .available_release
        .as_ref()
        .map(|r| r.name.clone())
        .unwrap_or_default();
    let release_notes = rt
        .available_release
        .as_ref()
        .map(|r| format_release_notes_preview(&r.notes))
        .unwrap_or_default();

    let next_app_status = if lang_changed {
        Some(if let Some(ref prepared) = rt.prepared_update {
            let ver = match prepared {
                PreparedUpdate::Portable { version, .. }
                | PreparedUpdate::Installer { version, .. } => version,
            };
            if en {
                format!("OPVS v{ver} verified (SHA-256 OK). Ready to restart.")
            } else {
                format!("OPVS v{ver} проверен (SHA-256 ОК). Готово к перезапуску.")
            }
        } else if let Some(ref rel) = rt.available_release {
            let size_lbl = if rel.asset.size > 0 {
                format!(" ({})", format_bytes(rel.asset.size))
            } else {
                String::new()
            };
            if en {
                format!("Update available: v{}{size_lbl}", rel.version)
            } else {
                format!("Доступно обновление: v{}{size_lbl}", rel.version)
            }
        } else {
            String::new()
        })
    } else {
        None
    };

    let check_busy = rt.app_check_busy;
    let downloading = rt.app_downloading;
    let catalog_loading = rt.catalog_loading;
    let catalog_busy = rt.catalog_busy;
    let catalog_active_id = rt.catalog_active_id.clone().unwrap_or_default();
    drop(rt);

    let adblock_last_label = format_relative_age(
        up_cfg.last_adblock_update_epoch,
        current_unix_epoch_secs(),
        en,
    );
    let adblock_busy = ui.get_web_busy() || st.web_store.adblock().is_lists_update_busy();

    let us = ui.global::<UpdatesState>();
    us.set_current_version(APP_VERSION.into());
    us.set_is_dev_mode(st.paths.mode == StorageMode::Dev);
    us.set_check_busy(check_busy);
    us.set_downloading(downloading);
    us.set_ready_to_apply(ready_to_apply);
    us.set_has_update(has_update);
    us.set_available_version(avail_ver.into());
    us.set_release_title(release_title.into());
    us.set_release_notes(release_notes.into());

    if let Some(ref status) = next_app_status {
        us.set_status_text(status.clone().into());
        if !catalog_loading && !catalog_busy {
            us.set_catalog_status("".into());
        }
    }

    us.set_auto_check_app(up_cfg.auto_check_app);
    us.set_channel_index(up_cfg.channel.to_index());
    us.set_auto_update_adblock(up_cfg.auto_update_adblock);
    us.set_adblock_interval_hours(up_cfg.normalized_adblock_interval_hours() as i32);
    us.set_adblock_last_label(adblock_last_label.into());
    us.set_adblock_busy(adblock_busy);

    us.set_catalog_loading(catalog_loading);
    us.set_catalog_busy(catalog_busy);
    us.set_catalog_active_id(catalog_active_id.into());

    sync_catalog_model(ui, st);
}

fn trigger_app_update_check(ui: &MainWindow, st: &AppState, silent: bool) -> bool {
    {
        let mut rt = st.updater_state.borrow_mut();
        if rt.app_check_busy || rt.app_downloading {
            return false;
        }
        rt.app_check_busy = true;
    }

    let en = is_en(st);
    let us = ui.global::<UpdatesState>();
    us.set_check_busy(true);
    if !silent {
        us.set_status_text(
            if en {
                "Checking GitHub Releases..."
            } else {
                "Проверка GitHub Releases..."
            }
            .into(),
        );
    }

    let (repo_override, channel) = {
        let cfg = st.updates_settings.borrow();
        (cfg.github_repo.clone(), cfg.channel)
    };
    let mode = st.paths.mode;
    let tx = st.updater_tx.clone();

    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("Ошибка runtime обновлений: {e}"))
            .and_then(|rt| {
                rt.block_on(check_github_releases(
                    &repo_override,
                    APP_VERSION,
                    channel,
                    mode,
                ))
                .map_err(|e| format!("{e:#}"))
            });
        let _ = tx.send(UpdaterEvent::AppCheckFinished { result, silent });
    });
    true
}

fn trigger_app_update_download(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    if st.paths.mode == StorageMode::Dev {
        ui.set_status_text(
            if en {
                "Dev build: automatic update installation is disabled"
            } else {
                "Dev-сборка: автоустановка обновлений отключена"
            }
            .into(),
        );
        return;
    }

    let release = {
        let mut rt = st.updater_state.borrow_mut();
        if rt.app_downloading {
            return;
        }
        let Some(rel) = rt.available_release.clone() else {
            return;
        };
        rt.app_downloading = true;
        rt.prepared_update = None;
        let cancel = Arc::new(AtomicBool::new(false));
        rt.app_download_cancel = Some(Arc::clone(&cancel));
        (rel, cancel)
    };
    let (rel, cancel) = release;

    let us = ui.global::<UpdatesState>();
    us.set_downloading(true);
    us.set_ready_to_apply(false);
    us.set_download_progress(0.0);
    us.set_download_detail("".into());
    us.set_status_text(
        if en {
            format!("Downloading v{}...", rel.version)
        } else {
            format!("Загрузка v{}...", rel.version)
        }
        .into(),
    );

    let paths = st.paths.clone();
    let force_portable = st.force_portable_arg;
    let tx = st.updater_tx.clone();

    std::thread::spawn(move || {
        let result = (|| -> Result<PreparedUpdate, String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Ошибка runtime загрузки: {e}"))?;
            let client = build_download_client(Duration::from_secs(DOWNLOAD_READ_TIMEOUT_SECS))
                .map_err(|e| format!("{e:#}"))?;
            let safe_name = Path::new(&rel.asset.name)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                .ok_or_else(|| format!("Недопустимое имя файла релиза: {}", rel.asset.name))?;
            let dest = paths.updates_dir().join("downloads").join(safe_name);
            let opts = DownloadOptions {
                max_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
                expected_sha256: Some(rel.asset.sha256.clone()),
                timeout: Duration::from_secs(DOWNLOAD_MAX_TOTAL_SECS),
            };

            let mut last_emit = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            let tx_prog = tx.clone();
            let dl = rt
                .block_on(download_to_file(
                    &client,
                    &rel.asset.download_url,
                    &dest,
                    &opts,
                    Some(&cancel),
                    |p| {
                        let done = p.total.is_some_and(|t| p.downloaded >= t);
                        if done
                            || last_emit.elapsed()
                                >= Duration::from_millis(PROGRESS_EMIT_INTERVAL_MS)
                        {
                            last_emit = Instant::now();
                            let _ = tx_prog.send(UpdaterEvent::AppDownloadProgress {
                                downloaded: p.downloaded,
                                total: p.total,
                            });
                        }
                    },
                ))
                .map_err(|e| format!("{e:#}"))?;

            prepare_downloaded_update(&paths, &rel, &dl.path, force_portable)
                .map_err(|e| format!("{e:#}"))
        })();

        let _ = tx.send(UpdaterEvent::AppDownloadFinished { result });
    });
}

fn trigger_catalog_refresh(ui: &MainWindow, st: &AppState, force: bool) {
    {
        let mut rt = st.updater_state.borrow_mut();
        if rt.catalog_loading {
            return;
        }
        rt.catalog_loading = true;
    }

    let en = is_en(st);
    let us = ui.global::<UpdatesState>();
    us.set_catalog_loading(true);
    us.set_catalog_status(
        if en {
            "Loading catalog..."
        } else {
            "Загрузка каталога..."
        }
        .into(),
    );

    let paths = st.paths.clone();
    let catalog_url = st.updates_settings.borrow().catalog_url.clone();
    let tx = st.updater_tx.clone();

    std::thread::spawn(move || {
        let result = (|| -> Result<(CatalogFetchOutcome, bool), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Ошибка runtime каталога: {e}"))?;
            match rt.block_on(fetch_catalog_registry(&paths, &catalog_url, force)) {
                Ok(outcome) => Ok((outcome, false)),
                Err(net_err) => {
                    // Фолбэк на встроенный `data/catalog/registry.json` (dev и офлайн-сборка)
                    let local_path = paths
                        .resource_dir
                        .join("data")
                        .join("catalog")
                        .join("registry.json");
                    if let Ok(raw) = fs::read_to_string(&local_path) {
                        if let Ok(mut reg) = parse_and_validate_registry(&raw) {
                            let _ = rt.block_on(enrich_registry_with_upstreams(&mut reg));
                            return Ok((
                                CatalogFetchOutcome {
                                    registry: reg,
                                    from_cache: true,
                                    not_modified: false,
                                },
                                true,
                            ));
                        }
                    }
                    Err(format!("{net_err:#}"))
                }
            }
        })();

        let _ = tx.send(UpdaterEvent::CatalogFetched { result });
    });
}

fn trigger_catalog_install(ui: &MainWindow, st: &AppState, item_id: &str) {
    let en = is_en(st);
    let (entry, cancel) = {
        let mut rt = st.updater_state.borrow_mut();
        if rt.catalog_busy {
            return;
        }
        let Some(entry) = rt
            .catalog_registry
            .as_ref()
            .and_then(|r| r.items.iter().find(|i| i.id == item_id))
            .cloned()
        else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        rt.catalog_busy = true;
        rt.catalog_active_id = Some(entry.id.clone());
        rt.catalog_cancel = Some(Arc::clone(&cancel));
        (entry, cancel)
    };

    let us = ui.global::<UpdatesState>();
    us.set_catalog_busy(true);
    us.set_catalog_active_id(entry.id.clone().into());
    us.set_catalog_progress(0.0);
    us.set_catalog_progress_detail(
        if en {
            format!("Downloading {}...", entry.display_name(true))
        } else {
            format!("Скачивание {}...", entry.display_name(false))
        }
        .into(),
    );

    let paths = st.paths.clone();
    let tx = st.updater_tx.clone();
    let id = entry.id.clone();
    let now_epoch = current_unix_epoch_secs();

    std::thread::spawn(move || {
        let result = (|| -> Result<CatalogInstallReport, String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Ошибка runtime каталога: {e}"))?;
            let mut last_emit = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            let tx_prog = tx.clone();
            let id_prog = id.clone();
            rt.block_on(install_catalog_item(
                &paths,
                &entry,
                APP_VERSION,
                now_epoch,
                Some(&cancel),
                |p| {
                    let done = p.total.is_some_and(|t| p.downloaded >= t);
                    if done
                        || last_emit.elapsed() >= Duration::from_millis(PROGRESS_EMIT_INTERVAL_MS)
                    {
                        last_emit = Instant::now();
                        let _ = tx_prog.send(UpdaterEvent::CatalogInstallProgress {
                            id: id_prog.clone(),
                            downloaded: p.downloaded,
                            total: p.total,
                        });
                    }
                },
            ))
            .map_err(|e| format!("{e:#}"))
        })();

        let _ = tx.send(UpdaterEvent::CatalogInstallFinished { id, result });
    });
}

fn reload_after_catalog_change(
    ui: &MainWindow,
    st: &AppState,
    kind: CatalogKind,
    item_id: &str,
    was_install: bool,
) {
    let en = is_en(st);
    match kind {
        CatalogKind::Plugin => {
            let _ = st.plugin_manager.ensure_plugins_dir();
            let enabled = st.enabled_plugins.borrow().clone();
            let _ = st.plugin_manager.rescan_and_sync(&enabled);
            if was_install && enabled.iter().any(|p| p.eq_ignore_ascii_case(item_id)) {
                if let Err(err) = st.plugin_manager.reload_plugin(item_id) {
                    warn!(plugin = %item_id, "Failed to reload updated plugin: {err}");
                }
            }
            sync_plugins_ui(ui, st);
            sync_omnibox_pill(ui, st);
        }
        CatalogKind::Skin => {
            let loaded = crate::skins::load_all_skins(
                &st.paths.user_themes_dir,
                &st.paths.bundled_themes_dir,
            );
            let wanted = st.config_theme.borrow().clone();
            if let Some(spec) = crate::skins::resolve_skin_id(&loaded, &wanted) {
                let removed_active = spec.id != wanted;
                let updated_active = !spec.id.starts_with("builtin:")
                    && (spec.id.eq_ignore_ascii_case(item_id)
                        || spec
                            .id
                            .rsplit(':')
                            .next()
                            .is_some_and(|slug| slug.eq_ignore_ascii_case(item_id)));
                if removed_active || updated_active {
                    crate::skins::apply_skin(ui, spec);
                    *st.config_theme.borrow_mut() = spec.id.clone();
                    let saved_accent = st.config_accent.borrow().clone();
                    if !saved_accent.is_empty() {
                        let _ = crate::skins::apply_accent(ui, &saved_accent, en);
                    }
                    let saved_tex = st.config_skin_texture.borrow().clone();
                    if !saved_tex.is_empty() {
                        let _ = crate::skins::apply_texture_file(ui, Path::new(&saved_tex));
                    }
                    crate::sync_secondary_windows_theme(ui, st);
                    if removed_active {
                        persist_app_config_now(st);
                    }
                }
            }
            *st.skins_list.borrow_mut() = loaded;
            crate::sync_skins_and_accents_ui(st);
        }
        CatalogKind::Binary => {}
    }
}

/// Подвязывает все коллбэки `UpdatesState` на `MainWindow`, загружает кэш Каталога
/// и проверяет наличие отложенной ошибки отката Portable-обновления (`last_error.txt`).
pub(super) fn bind_updates_handlers(ui: &MainWindow, st: &AppState) {
    if let Some(cached) = load_cached_registry(&st.paths) {
        st.updater_state.borrow_mut().catalog_registry = Some(cached);
    }

    let us = ui.global::<UpdatesState>();
    us.set_catalog_items(ModelRc::from(st.catalog_model.clone()));

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_check_app_updates(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = trigger_app_update_check(&ui, &st, false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_download_app_update(move || {
            if let Some(ui) = ui_weak.upgrade() {
                trigger_app_update_download(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_cancel_app_download(move || {
            if let Some(flag) = st.updater_state.borrow().app_download_cancel.as_ref() {
                flag.store(true, Ordering::Release);
            }
            if let Some(ui) = ui_weak.upgrade() {
                let en = is_en(&st);
                ui.global::<UpdatesState>().set_download_detail(
                    if en {
                        "Cancelling..."
                    } else {
                        "Отмена..."
                    }
                    .into(),
                );
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_apply_app_update(move || {
            let prepared = st.updater_state.borrow_mut().prepared_update.take();
            let Some(prepared) = prepared else {
                return;
            };
            *st.pending_prepared_update.borrow_mut() = Some(prepared);
            if let Some(ui) = ui_weak.upgrade() {
                info!("Initiating graceful shutdown to apply prepared OPVS update");
                crate::quit_app(&ui);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_skip_app_update(move || {
            let skipped = {
                let mut rt = st.updater_state.borrow_mut();
                if let Some(flag) = rt.app_download_cancel.as_ref() {
                    flag.store(true, Ordering::Release);
                }
                let ver = rt.available_release.as_ref().map(|r| r.version.clone());
                rt.available_release = None;
                rt.prepared_update = None;
                ver
            };
            if let Some(ver) = skipped {
                st.updates_settings.borrow_mut().skipped_version = ver.clone();
                persist_app_config_now(&st);
                if let Some(ui) = ui_weak.upgrade() {
                    let en = is_en(&st);
                    sync_updates_ui(&ui, &st);
                    let msg = if en {
                        format!("Skipped OPVS v{ver}")
                    } else {
                        format!("Версия OPVS v{ver} пропущена")
                    };
                    ui.global::<UpdatesState>()
                        .set_status_text(msg.clone().into());
                    ui.set_status_text(msg.into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_toggle_auto_check_app(move || {
            {
                let mut cfg = st.updates_settings.borrow_mut();
                cfg.auto_check_app = !cfg.auto_check_app;
            }
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                sync_updates_ui(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_select_channel(move |idx| {
            let next = UpdateChannel::from_index(idx);
            {
                let mut cfg = st.updates_settings.borrow_mut();
                if cfg.channel == next {
                    return;
                }
                cfg.channel = next;
                cfg.skipped_version.clear();
            }
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                sync_updates_ui(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_toggle_auto_update_adblock(move || {
            {
                let mut cfg = st.updates_settings.borrow_mut();
                cfg.auto_update_adblock = !cfg.auto_update_adblock;
            }
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                sync_updates_ui(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_select_adblock_interval(move |hours| {
            let clamped = (hours.max(1) as u32).clamp(
                opvs_core::config::MIN_ADBLOCK_UPDATE_INTERVAL_HOURS,
                opvs_core::config::MAX_ADBLOCK_UPDATE_INTERVAL_HOURS,
            );
            st.updates_settings
                .borrow_mut()
                .adblock_update_interval_hours = clamped;
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                sync_updates_ui(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_update_adblock_now(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = trigger_adblock_lists_update(&ui, &st, true, false);
                sync_updates_ui(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_refresh_catalog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                // Используем условный запрос по ETag / If-Modified-Since (304 если реестр не менялся)
                trigger_catalog_refresh(&ui, &st, false);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_set_catalog_filter(move |filter| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<UpdatesState>().set_catalog_filter(filter);
                sync_catalog_model(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_install_catalog_item(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                trigger_catalog_install(&ui, &st, id.as_str());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_uninstall_catalog_item(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if st.updater_state.borrow().catalog_busy {
                return;
            }
            let en = is_en(&st);
            let id_str = id.to_string();
            let fallback_entry = st
                .updater_state
                .borrow()
                .catalog_registry
                .as_ref()
                .and_then(|r| r.items.iter().find(|i| i.id.eq_ignore_ascii_case(&id_str)))
                .cloned();
            let prev_kind = load_catalog_state(&st.paths)
                .entries
                .get(&id_str)
                .map(|e| e.kind)
                .or_else(|| fallback_entry.as_ref().map(|e| e.kind));

            if prev_kind == Some(CatalogKind::Plugin) {
                let _ = st.plugin_manager.set_plugin_enabled(&id_str, false);
                st.enabled_plugins
                    .borrow_mut()
                    .retain(|p| !p.eq_ignore_ascii_case(&id_str));
                persist_app_config_now(&st);
            }

            match uninstall_catalog_item(&st.paths, &id_str, fallback_entry.as_ref()) {
                Ok(true) => {
                    if let Some(kind) = prev_kind {
                        reload_after_catalog_change(&ui, &st, kind, &id_str, false);
                    }
                    sync_catalog_model(&ui, &st);
                    let msg = if en {
                        format!("Removed from catalog: {id_str}")
                    } else {
                        format!("Удалено из каталога: {id_str}")
                    };
                    ui.set_status_text(msg.into());
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(item = %id_str, "Failed to uninstall catalog item: {err:#}");
                    let loc = localize_updater_error(&format!("{err:#}"), en);
                    ui.set_status_text(format!("Catalog: {loc}").into());
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        us.on_cancel_catalog_download(move || {
            if let Some(flag) = st.updater_state.borrow().catalog_cancel.as_ref() {
                flag.store(true, Ordering::Release);
            }
            if let Some(ui) = ui_weak.upgrade() {
                let en = is_en(&st);
                ui.global::<UpdatesState>().set_catalog_progress_detail(
                    if en {
                        "Cancelling..."
                    } else {
                        "Отмена..."
                    }
                    .into(),
                );
            }
        });
    }

    sync_updates_ui(ui, st);

    if let Some(err_msg) = take_last_update_error(&st.paths) {
        warn!(error = %err_msg, "Previous portable update failed and rolled back");
        let en = is_en(st);
        let msg = if en {
            format!("Update failed (rolled back): {err_msg}")
        } else {
            format!("Ошибка обновления (выполнен откат): {err_msg}")
        };
        ui.global::<UpdatesState>()
            .set_status_text(msg.clone().into());
        ui.set_status_text(msg.into());
    }
}

/// Обрабатывает события фоновых задач Центра обновлений и Каталога на главном потоке UI.
pub(super) fn handle_updater_event(
    ui: &MainWindow,
    st: &AppState,
    app_sched: &mut AppAutoCheckScheduler,
    ev: UpdaterEvent,
) {
    let en = is_en(st);
    let us = ui.global::<UpdatesState>();

    match ev {
        UpdaterEvent::AppCheckFinished { result, silent } => {
            st.updater_state.borrow_mut().app_check_busy = false;
            us.set_check_busy(false);

            match result {
                Ok(UpdateCheckOutcome::UpToDate { latest_version, .. }) => {
                    app_sched.mark_finished(true, Instant::now());
                    let now_epoch = current_unix_epoch_secs();
                    if now_epoch > 0 {
                        st.updates_settings.borrow_mut().last_app_check_epoch = now_epoch;
                        persist_app_config_now(st);
                    }
                    {
                        let mut rt = st.updater_state.borrow_mut();
                        rt.available_release = None;
                        rt.prepared_update = None;
                    }
                    sync_updates_ui(ui, st);
                    let msg = match (en, latest_version) {
                        (true, Some(v)) => format!("Up to date (latest: v{v})"),
                        (true, None) => "Up to date (no releases published yet)".to_string(),
                        (false, Some(v)) => format!("Установлена актуальная версия (v{v})"),
                        (false, None) => "Актуальная версия (релизов пока нет)".to_string(),
                    };
                    us.set_status_text(msg.clone().into());
                    if !silent {
                        ui.set_status_text(msg.into());
                    }
                }
                Ok(UpdateCheckOutcome::Available(rel)) => {
                    app_sched.mark_finished(true, Instant::now());
                    let now_epoch = current_unix_epoch_secs();
                    let is_skipped = {
                        let mut cfg = st.updates_settings.borrow_mut();
                        if now_epoch > 0 {
                            cfg.last_app_check_epoch = now_epoch;
                        }
                        if !silent {
                            cfg.skipped_version.clear();
                        }
                        silent
                            && !cfg.skipped_version.is_empty()
                            && cfg
                                .skipped_version
                                .trim_start_matches('v')
                                .eq_ignore_ascii_case(rel.version.trim_start_matches('v'))
                    };
                    persist_app_config_now(st);

                    if is_skipped {
                        info!(version = %rel.version, "Skipped release muted during auto-check");
                        return;
                    }

                    let ver = rel.version.clone();
                    let size_lbl = if rel.asset.size > 0 {
                        format!(" ({})", format_bytes(rel.asset.size))
                    } else {
                        String::new()
                    };
                    let kept_prepared = {
                        let mut rt = st.updater_state.borrow_mut();
                        let same_prepared = rt.prepared_update.as_ref().is_some_and(|p| {
                            let pver = match p {
                                PreparedUpdate::Portable { version, .. }
                                | PreparedUpdate::Installer { version, .. } => version.as_str(),
                            };
                            pver.trim_start_matches('v')
                                .eq_ignore_ascii_case(rel.version.trim_start_matches('v'))
                        });
                        rt.available_release = Some(rel);
                        if !same_prepared {
                            rt.prepared_update = None;
                        }
                        same_prepared
                    };
                    sync_updates_ui(ui, st);
                    let msg = if kept_prepared {
                        if en {
                            format!("OPVS v{ver} verified (SHA-256 OK). Ready to restart.")
                        } else {
                            format!("OPVS v{ver} проверен (SHA-256 ОК). Готово к перезапуску.")
                        }
                    } else if en {
                        format!("Update available: v{ver}{size_lbl}")
                    } else {
                        format!("Доступно обновление: v{ver}{size_lbl}")
                    };
                    us.set_status_text(msg.clone().into());
                    if !silent {
                        ui.set_status_text(msg.into());
                    } else {
                        info!(version = %ver, "Background OPVS update check found new release");
                    }
                }
                Err(err) => {
                    app_sched.mark_finished(false, Instant::now());
                    warn!(silent, "OPVS update check failed: {err}");
                    if !silent {
                        let loc = localize_updater_error(&err, en);
                        us.set_status_text(loc.clone().into());
                        ui.set_status_text(format!("Update: {loc}").into());
                    }
                }
            }
        }
        UpdaterEvent::AppDownloadProgress { downloaded, total } => {
            us.set_download_progress(progress_fraction(downloaded, total));
            us.set_download_detail(format_dl_progress(downloaded, total).into());
        }
        UpdaterEvent::AppDownloadFinished { result } => {
            {
                let mut rt = st.updater_state.borrow_mut();
                rt.app_downloading = false;
                rt.app_download_cancel = None;
            }
            us.set_downloading(false);

            match result {
                Ok(prepared) => {
                    let ver = match &prepared {
                        PreparedUpdate::Portable { version, .. }
                        | PreparedUpdate::Installer { version, .. } => version.clone(),
                    };
                    let was_skipped = {
                        let skipped = st.updates_settings.borrow().skipped_version.clone();
                        !skipped.is_empty()
                            && skipped
                                .trim_start_matches('v')
                                .eq_ignore_ascii_case(ver.trim_start_matches('v'))
                    };
                    if was_skipped {
                        info!(version = %ver, "Discarding downloaded update because version was skipped");
                        sync_updates_ui(ui, st);
                        return;
                    }
                    st.updater_state.borrow_mut().prepared_update = Some(prepared);
                    sync_updates_ui(ui, st);
                    let msg = if en {
                        format!("OPVS v{ver} verified (SHA-256 OK). Ready to restart.")
                    } else {
                        format!("OPVS v{ver} проверен (SHA-256 ОК). Готово к перезапуску.")
                    };
                    us.set_status_text(msg.clone().into());
                    ui.set_status_text(msg.into());
                }
                Err(err) => {
                    warn!("OPVS update download/prepare failed: {err}");
                    sync_updates_ui(ui, st);
                    let loc = localize_updater_error(&err, en);
                    us.set_status_text(loc.clone().into());
                    ui.set_status_text(format!("Update: {loc}").into());
                }
            }
        }
        UpdaterEvent::CatalogFetched { result } => {
            st.updater_state.borrow_mut().catalog_loading = false;
            us.set_catalog_loading(false);

            match result {
                Ok((outcome, from_local_bundle)) => {
                    let count = outcome.registry.items.len();
                    st.updater_state.borrow_mut().catalog_registry = Some(outcome.registry);
                    sync_catalog_model(ui, st);
                    let msg = if from_local_bundle {
                        if en {
                            format!("Local catalog ({count} items)")
                        } else {
                            format!("Локальный каталог ({count} эл.)")
                        }
                    } else if outcome.not_modified {
                        if en {
                            format!("Catalog up to date ({count} items)")
                        } else {
                            format!("Каталог актуален ({count} эл.)")
                        }
                    } else if outcome.from_cache {
                        if en {
                            format!("Cached catalog ({count} items)")
                        } else {
                            format!("Кэш каталога ({count} эл.)")
                        }
                    } else if en {
                        format!("Catalog loaded ({count} items)")
                    } else {
                        format!("Каталог загружен ({count} эл.)")
                    };
                    us.set_catalog_status(msg.into());
                }
                Err(err) => {
                    warn!("Catalog fetch failed: {err}");
                    let loc = localize_updater_error(&err, en);
                    us.set_catalog_status(loc.clone().into());
                    ui.set_status_text(format!("Catalog: {loc}").into());
                }
            }
        }
        UpdaterEvent::CatalogInstallProgress {
            id,
            downloaded,
            total,
        } => {
            us.set_catalog_progress(progress_fraction(downloaded, total));
            us.set_catalog_progress_detail(
                format!("{id} • {}", format_dl_progress(downloaded, total)).into(),
            );
        }
        UpdaterEvent::CatalogInstallFinished { id, result } => {
            {
                let mut rt = st.updater_state.borrow_mut();
                rt.catalog_busy = false;
                rt.catalog_active_id = None;
                rt.catalog_cancel = None;
            }
            us.set_catalog_busy(false);
            us.set_catalog_active_id("".into());
            us.set_catalog_progress(0.0);
            us.set_catalog_progress_detail("".into());

            match result {
                Ok(report) => {
                    reload_after_catalog_change(ui, st, report.kind, &report.id, true);
                    sync_catalog_model(ui, st);
                    let msg = if en {
                        format!("Installed {} v{} (SHA-256 OK)", report.id, report.version)
                    } else {
                        format!(
                            "Установлено: {} v{} (SHA-256 ОК)",
                            report.id, report.version
                        )
                    };
                    us.set_catalog_status(msg.clone().into());
                    ui.set_status_text(msg.into());
                }
                Err(err) => {
                    warn!(item = %id, "Catalog install failed: {err}");
                    sync_catalog_model(ui, st);
                    let loc = localize_updater_error(&err, en);
                    us.set_catalog_status(loc.clone().into());
                    ui.set_status_text(format!("Catalog ({id}): {loc}").into());
                }
            }
        }
    }
}

pub(super) fn poll_app_auto_check(
    ui: &MainWindow,
    st: &AppState,
    sched: &mut AppAutoCheckScheduler,
) {
    let now = Instant::now();
    let now_epoch = current_unix_epoch_secs();
    if now_epoch == 0 {
        return;
    }
    let due = {
        let updates = st.updates_settings.borrow();
        sched.should_trigger(now, now_epoch, &updates)
    };
    if due && trigger_app_update_check(ui, st, true) {
        sched.mark_started();
    }
}

/// Запускает фоновое обновление списков фильтров OPVS Shield (`force = true` для ручной кнопки,
/// `force = false, silent = true` для тихой периодической проверки по `ETag` / `If-Modified-Since`).
pub(super) fn trigger_adblock_lists_update(
    ui: &MainWindow,
    st: &AppState,
    force: bool,
    silent: bool,
) -> bool {
    if ui.get_web_busy() {
        return false;
    }
    let en = is_en(st);
    if st.web_store.adblock().is_lists_update_busy() {
        if !silent {
            ui.set_status_text(
                if en {
                    "Filter lists update is already running..."
                } else {
                    "Обновление фильтров уже выполняется..."
                }
                .into(),
            );
        }
        return false;
    }

    set_adblock_busy_ui(ui, true);
    if !silent {
        ui.set_web_busy(true);
        ui.set_status_text(
            if en {
                "Updating OPVS Shield filter lists..."
            } else {
                "Обновляю списки фильтров OPVS Shield..."
            }
            .into(),
        );
    }

    let engine = st.web_store.adblock().clone();
    let tx = st.web_tx.clone();
    std::thread::spawn(move || {
        let result = engine.update_adblock_lists_blocking(force);
        let _ = tx.send(WebTaskResult::ListsUpdated { result, silent });
    });
    true
}

pub(super) fn poll_adblock_auto_update(
    ui: &MainWindow,
    st: &AppState,
    sched: &mut AdBlockAutoUpdateScheduler,
) {
    let now = Instant::now();
    let now_epoch = current_unix_epoch_secs();
    if now_epoch == 0 {
        return;
    }
    let mod_web_enabled = match st.manager.try_lock() {
        Ok(m) => m.is_enabled("mod-web"),
        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner().is_enabled("mod-web"),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
    .unwrap_or(false);
    let active_blocker = st.web_store.adblock().active_blocker();
    let due = {
        let updates = st.updates_settings.borrow();
        sched.should_trigger(now, now_epoch, &updates, mod_web_enabled, active_blocker)
    };
    if due && trigger_adblock_lists_update(ui, st, false, true) {
        sched.mark_started();
    }
}

pub(super) fn handle_adblock_lists_result(
    ui: &MainWindow,
    st: &AppState,
    sched: &mut AdBlockAutoUpdateScheduler,
    result: Result<AdBlockUpdateOutcome, String>,
    silent: bool,
) {
    let en = is_en(st);
    if !silent {
        ui.set_web_busy(false);
    }
    set_adblock_busy_ui(
        ui,
        ui.get_web_busy() || st.web_store.adblock().is_lists_update_busy(),
    );

    match result {
        Ok(outcome) => {
            sched.mark_finished(true, Instant::now());
            let now_epoch = current_unix_epoch_secs();
            if now_epoch > 0 {
                st.updates_settings.borrow_mut().last_adblock_update_epoch = now_epoch;
                persist_app_config_now(st);
            }
            sync_web_ui(ui, st);
            sync_updates_ui(ui, st);
            if !silent {
                let msg = if outcome.changed {
                    if en {
                        format!("AdBlock lists updated: {} rules", outcome.rules)
                    } else {
                        format!("Фильтры OPVS Shield обновлены: {} правил", outcome.rules)
                    }
                } else if en {
                    format!("AdBlock lists are up to date ({} rules)", outcome.rules)
                } else {
                    format!("Фильтры OPVS Shield актуальны ({} правил)", outcome.rules)
                };
                ui.set_status_text(msg.into());
            } else if outcome.changed {
                info!(
                    rules = outcome.rules,
                    updated_lists = outcome.updated_lists,
                    unchanged_lists = outcome.unchanged_lists,
                    "Background OPVS Shield filter update applied"
                );
            }
        }
        Err(err) => {
            sched.mark_finished(false, Instant::now());
            warn!(silent, "mod-web: failed to update filter lists: {err}");
            sync_web_ui(ui, st);
            sync_updates_ui(ui, st);
            if !silent {
                ui.set_status_text(format!("AdBlock: {err}").into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_auto_check_scheduler_respects_delay_interval_and_error_backoff() {
        let t0 = Instant::now();
        let mut sched = AppAutoCheckScheduler::new(t0);
        let mut updates = UpdatesSettings::default();
        let epoch0 = 1_760_000_000u64;

        assert!(!sched.should_trigger(
            t0 + Duration::from_secs(APP_CHECK_STARTUP_DELAY_SECS - 1),
            epoch0,
            &updates,
        ));
        let t_ready = t0 + Duration::from_secs(APP_CHECK_STARTUP_DELAY_SECS);
        assert!(sched.should_trigger(t_ready, epoch0, &updates));

        sched.mark_started();
        assert!(!sched.should_trigger(t_ready + Duration::from_secs(2), epoch0 + 2, &updates));

        sched.mark_finished(false, t_ready + Duration::from_secs(5));
        assert!(!sched.should_trigger(
            t_ready + Duration::from_secs(APP_CHECK_ERROR_BACKOFF_SECS),
            epoch0 + APP_CHECK_ERROR_BACKOFF_SECS,
            &updates,
        ));
        assert!(sched.should_trigger(
            t_ready + Duration::from_secs(5 + APP_CHECK_ERROR_BACKOFF_SECS),
            epoch0 + 5 + APP_CHECK_ERROR_BACKOFF_SECS,
            &updates,
        ));

        updates.auto_check_app = false;
        assert!(!sched.should_trigger(
            t_ready + Duration::from_secs(5 + APP_CHECK_ERROR_BACKOFF_SECS),
            epoch0 + 5 + APP_CHECK_ERROR_BACKOFF_SECS,
            &updates,
        ));
    }

    #[test]
    fn adblock_scheduler_respects_startup_delay_blocker_mode_and_error_backoff() {
        let t0 = Instant::now();
        let mut sched = AdBlockAutoUpdateScheduler::new(t0);
        let mut updates = UpdatesSettings::default();
        let epoch0 = 1_760_000_000u64;

        assert!(!sched.should_trigger(
            t0 + Duration::from_secs(ADBLOCK_STARTUP_DELAY_SECS - 1),
            epoch0,
            &updates,
            true,
            BlockerKind::Builtin,
        ));

        let t_ready = t0 + Duration::from_secs(ADBLOCK_STARTUP_DELAY_SECS);
        assert!(!sched.should_trigger(t_ready, epoch0, &updates, false, BlockerKind::Builtin));
        assert!(!sched.should_trigger(t_ready, epoch0, &updates, true, BlockerKind::Adguard));
        assert!(sched.should_trigger(t_ready, epoch0, &updates, true, BlockerKind::Builtin));

        sched.mark_started();
        assert!(!sched.should_trigger(
            t_ready + Duration::from_secs(1),
            epoch0 + 1,
            &updates,
            true,
            BlockerKind::Builtin,
        ));

        let t_err = t_ready + Duration::from_secs(5);
        sched.mark_finished(false, t_err);
        assert!(!sched.should_trigger(
            t_err + Duration::from_secs(ADBLOCK_ERROR_BACKOFF_SECS - 1),
            epoch0 + ADBLOCK_ERROR_BACKOFF_SECS,
            &updates,
            true,
            BlockerKind::Builtin,
        ));
        assert!(sched.should_trigger(
            t_err + Duration::from_secs(ADBLOCK_ERROR_BACKOFF_SECS),
            epoch0 + ADBLOCK_ERROR_BACKOFF_SECS,
            &updates,
            true,
            BlockerKind::Builtin,
        ));

        sched.mark_started();
        let t_ok = t_err + Duration::from_secs(ADBLOCK_ERROR_BACKOFF_SECS + 3);
        let ok_epoch = epoch0 + ADBLOCK_ERROR_BACKOFF_SECS + 3;
        sched.mark_finished(true, t_ok);
        updates.last_adblock_update_epoch = ok_epoch;
        assert!(!sched.should_trigger(
            t_ok + Duration::from_secs(60),
            ok_epoch + 3600,
            &updates,
            true,
            BlockerKind::Builtin,
        ));
        assert!(sched.should_trigger(
            t_ok + Duration::from_secs(60),
            ok_epoch + u64::from(updates.normalized_adblock_interval_hours()) * 3600,
            &updates,
            true,
            BlockerKind::Builtin,
        ));
    }

    #[test]
    fn release_notes_preview_truncates_safely() {
        let long = "line1\n\nline2\n".repeat(40);
        let preview = format_release_notes_preview(&long);
        assert!(!preview.is_empty());
        assert!(preview.lines().count() <= 5);
        assert_eq!(format_release_notes_preview("   \n\t "), "");
    }

    #[test]
    fn updater_errors_localize_for_english_ui() {
        let ru = "Превышен лимит запросов GitHub API (HTTP 403), попробуй позже";
        assert_eq!(localize_updater_error(ru, false), ru);
        assert_eq!(
            localize_updater_error(ru, true),
            "GitHub API rate limit exceeded (HTTP 403), try again later"
        );
        assert_eq!(
            localize_updater_error("SHA-256 не совпал для 'yt-dlp'", true),
            "SHA-256 checksum mismatch — file rejected"
        );
    }
}
