pub mod api;
pub mod manifest;
pub mod provider_bridge;
pub mod sandbox;
pub mod storage;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use opvs_core::{EventBus, MediaProviderRegistry, OpvsEvent};
use serde_json::{json, Value as JsonValue};
use tokio::sync::broadcast::error::TryRecvError;
use tracing::{info, warn};

pub use api::{
    PluginAction, PluginPillMenuItem, PluginPillState, PluginSettingState, PluginSnapshot,
    PluginStatus, PluginTaskState, PluginWatchedState,
};
pub use manifest::{
    LoadedManifest, PluginManifest, PluginPermission, PluginSettingDefault, PluginSettingKind,
    PluginSettingOption, PluginSettingSpec,
};

use api::{map_opvs_event, resolve_setting_state};
use manifest::load_manifest_from_dir;
use sandbox::PluginWorker;
use storage::PluginStorage;

const BUS_POLL_INTERVAL: Duration = Duration::from_millis(25);

struct PluginRecord {
    id: String,
    dir: PathBuf,
    loaded: Option<LoadedManifest>,
    enabled: bool,
    status: PluginStatus,
    last_error: Option<String>,
    worker: Option<PluginWorker>,
}

impl PluginRecord {
    fn snapshot(&self) -> PluginSnapshot {
        let (name, name_en, version, author, description, description_en, permissions, settings) =
            match &self.loaded {
                Some(lm) => (
                    lm.manifest.name.clone(),
                    lm.manifest.name_en.clone(),
                    lm.manifest.version.clone(),
                    lm.manifest.author.clone(),
                    lm.manifest.description.clone(),
                    lm.manifest.description_en.clone(),
                    lm.manifest.permissions.clone(),
                    lm.manifest.settings.clone(),
                ),
                None => (
                    self.dir
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| self.id.clone()),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    Vec::new(),
                    Vec::new(),
                ),
            };

        let registered_providers = self
            .worker
            .as_ref()
            .map(|w| w.registered_providers().to_vec())
            .unwrap_or_default();

        let runtime_error = self.worker.as_ref().and_then(|w| w.last_error());
        let last_error = runtime_error.or_else(|| self.last_error.clone());

        PluginSnapshot {
            id: self.id.clone(),
            name,
            name_en,
            version,
            author,
            description,
            description_en,
            dir: self.dir.clone(),
            enabled: self.enabled,
            status: self.status,
            permissions,
            registered_providers,
            settings,
            last_error,
        }
    }
}

struct BusRelayHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl BusRelayHandle {
    fn stop(&mut self) {
        let (lock, cvar) = &*self.stop;
        {
            let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
            *flag = true;
        }
        cvar.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct ManagerState {
    plugins: BTreeMap<String, PluginRecord>,
    action_rx: mpsc::Receiver<PluginAction>,
}

struct PluginManagerInner {
    plugins_dir: PathBuf,
    shared_assets_dir: Option<PathBuf>,
    registry: MediaProviderRegistry,
    action_tx: mpsc::Sender<PluginAction>,
    op_lock: Mutex<()>,
    state: Mutex<ManagerState>,
    bus_relay: Mutex<Option<BusRelayHandle>>,
}

/// Потокобезопасный менеджер внешних Luau-плагинов OPVS.
#[derive(Clone)]
pub struct PluginManager {
    inner: Arc<PluginManagerInner>,
}

impl PluginManager {
    pub fn new(
        plugins_dir: PathBuf,
        shared_assets_dir: Option<PathBuf>,
        registry: MediaProviderRegistry,
    ) -> Self {
        let (action_tx, action_rx) = mpsc::channel();
        Self {
            inner: Arc::new(PluginManagerInner {
                plugins_dir,
                shared_assets_dir,
                registry,
                action_tx,
                op_lock: Mutex::new(()),
                state: Mutex::new(ManagerState {
                    plugins: BTreeMap::new(),
                    action_rx,
                }),
                bus_relay: Mutex::new(None),
            }),
        }
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.inner.plugins_dir
    }

    pub fn ensure_plugins_dir(&self) -> Result<PathBuf> {
        fs::create_dir_all(&self.inner.plugins_dir).with_context(|| {
            format!(
                "не удалось создать каталог плагинов {}",
                self.inner.plugins_dir.display()
            )
        })?;
        Ok(self.inner.plugins_dir.clone())
    }

    pub fn attach_event_bus(&self, bus: &EventBus) {
        self.stop_bus_relay();

        let mut rx = bus.subscribe();
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_clone = Arc::clone(&stop);
        let mgr = self.clone();

        let thread = thread::Builder::new()
            .name("opvs-plugin-bus".to_string())
            .spawn(move || loop {
                loop {
                    match rx.try_recv() {
                        Ok(ev) => mgr.dispatch_opvs_event(&ev),
                        Err(TryRecvError::Lagged(skipped)) => {
                            warn!(skipped, "Ретранслятор событий плагинов пропустил сообщения");
                            continue;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Closed) => return,
                    }
                }

                let (lock, cvar) = &*stop_clone;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    return;
                }
                let (guard, _) = cvar
                    .wait_timeout(guard, BUS_POLL_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    return;
                }
            })
            .ok();

        if thread.is_some() {
            let mut relay_guard = self
                .inner
                .bus_relay
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *relay_guard = Some(BusRelayHandle { stop, thread });
        }
    }

    pub fn emit_custom_event(&self, name: &str, payload: JsonValue) {
        let clean = name.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return;
        }
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        for rec in state.plugins.values() {
            let wants_events = rec
                .loaded
                .as_ref()
                .map(|m| m.has_permission(PluginPermission::Events))
                .unwrap_or(false);
            if wants_events {
                if let Some(worker) = &rec.worker {
                    worker.send_event(clean.clone(), payload.clone());
                }
            }
        }
    }

    pub fn dispatch_opvs_event(&self, event: &OpvsEvent) {
        let Some((name, payload)) = map_opvs_event(event) else {
            return;
        };
        self.emit_custom_event(name, payload);
    }

    pub fn invoke_command(&self, plugin_id: &str, command: &str, arg: &str) -> Result<()> {
        let key = plugin_id.trim().to_ascii_lowercase();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = state.plugins.get(&key) else {
            bail!("плагин '{plugin_id}' не найден");
        };
        let Some(worker) = rec.worker.as_ref() else {
            bail!("плагин '{plugin_id}' не запущен");
        };
        worker.send_command(command.to_string(), arg.to_string())
    }

    pub fn plugin_settings(&self, plugin_id: &str) -> Result<Vec<PluginSettingState>> {
        let key = plugin_id.trim().to_ascii_lowercase();
        let (loaded, dir, worker_storage) = {
            let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = state.plugins.get(&key) else {
                bail!("плагин '{plugin_id}' не найден");
            };
            let Some(loaded) = rec.loaded.clone() else {
                return Ok(Vec::new());
            };
            let ws = rec.worker.as_ref().and_then(PluginWorker::storage);
            (loaded, rec.dir.clone(), ws)
        };

        if loaded.manifest.settings.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(shared_storage) = worker_storage {
            let st = shared_storage.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(loaded
                .manifest
                .settings
                .iter()
                .map(|spec| resolve_setting_state(spec, st.get(&spec.key)))
                .collect());
        }

        if loaded.has_permission(PluginPermission::Storage) {
            let st = PluginStorage::open(&dir);
            return Ok(loaded
                .manifest
                .settings
                .iter()
                .map(|spec| resolve_setting_state(spec, st.get(&spec.key)))
                .collect());
        }

        Ok(loaded
            .manifest
            .settings
            .iter()
            .map(|spec| resolve_setting_state(spec, None))
            .collect())
    }

    pub fn set_plugin_setting(
        &self,
        plugin_id: &str,
        setting_key: &str,
        value: JsonValue,
    ) -> Result<PluginSettingState> {
        let _op = self.inner.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let key = plugin_id.trim().to_ascii_lowercase();

        let (loaded, dir, worker_storage) = {
            let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = state.plugins.get(&key) else {
                bail!("плагин '{plugin_id}' не найден");
            };
            let Some(loaded) = rec.loaded.clone() else {
                bail!("манифест плагина '{plugin_id}' не загружен");
            };
            let ws = rec.worker.as_ref().and_then(PluginWorker::storage);
            (loaded, rec.dir.clone(), ws)
        };

        let Some(spec) = loaded.manifest.find_setting(setting_key).cloned() else {
            bail!("настройка '{setting_key}' не описана в plugin.toml");
        };
        if !spec.kind.is_persisted() {
            bail!("настройка '{}' является действием (action)", spec.key);
        }
        if !loaded.has_permission(PluginPermission::Storage) {
            bail!("у плагина '{}' нет права 'storage'", loaded.manifest.id);
        }

        let normalized: Option<JsonValue> = match spec.kind {
            PluginSettingKind::Toggle => match value {
                JsonValue::Bool(b) => Some(JsonValue::Bool(b)),
                JsonValue::Null => None,
                _ => bail!("ожидалось логическое значение для '{}'", spec.key),
            },
            PluginSettingKind::Select => match value {
                JsonValue::String(raw) => {
                    let s = raw.trim().to_string();
                    if !spec.options.iter().any(|o| o.value == s) {
                        bail!("недопустимый вариант '{s}' для '{}'", spec.key);
                    }
                    Some(JsonValue::String(s))
                }
                JsonValue::Null => None,
                _ => bail!("ожидалась строка для '{}'", spec.key),
            },
            PluginSettingKind::Text | PluginSettingKind::Secret | PluginSettingKind::Path => {
                match value {
                    JsonValue::String(raw) => {
                        let clean = raw.trim().to_string();
                        if clean.is_empty() {
                            None
                        } else {
                            Some(JsonValue::String(clean))
                        }
                    }
                    JsonValue::Null => None,
                    _ => bail!("ожидалась строка для '{}'", spec.key),
                }
            }
            PluginSettingKind::Action => unreachable!(),
        };

        let resolved = if let Some(shared_storage) = worker_storage {
            let mut st = shared_storage.lock().unwrap_or_else(|e| e.into_inner());
            match &normalized {
                Some(v) => st.set(&spec.key, v.clone())?,
                None => {
                    let _ = st.remove(&spec.key)?;
                }
            }
            resolve_setting_state(&spec, st.get(&spec.key))
        } else {
            let mut st = PluginStorage::open(&dir);
            match &normalized {
                Some(v) => st.set(&spec.key, v.clone())?,
                None => {
                    let _ = st.remove(&spec.key)?;
                }
            }
            resolve_setting_state(&spec, st.get(&spec.key))
        };

        self.notify_setting_changed(
            &key,
            &spec,
            &resolved,
            normalized.unwrap_or(JsonValue::Null),
            loaded.has_permission(PluginPermission::Events),
        );

        Ok(resolved)
    }

    pub fn reset_plugin_setting(
        &self,
        plugin_id: &str,
        setting_key: &str,
    ) -> Result<PluginSettingState> {
        self.set_plugin_setting(plugin_id, setting_key, JsonValue::Null)
    }

    pub fn trigger_plugin_action(&self, plugin_id: &str, setting_key: &str) -> Result<()> {
        let key = plugin_id.trim().to_ascii_lowercase();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = state.plugins.get(&key) else {
            bail!("плагин '{plugin_id}' не найден");
        };
        let Some(loaded) = rec.loaded.as_ref() else {
            bail!("манифест плагина '{plugin_id}' не загружен");
        };
        let Some(spec) = loaded.manifest.find_setting(setting_key) else {
            bail!("действие '{setting_key}' не найдено в plugin.toml");
        };
        if spec.kind != PluginSettingKind::Action {
            bail!("поле '{}' не является действием (action)", spec.key);
        }
        let Some(worker) = rec.worker.as_ref() else {
            bail!("включи плагин, чтобы выполнить это действие");
        };
        worker.send_command(spec.command.clone(), String::new())
    }

    fn notify_setting_changed(
        &self,
        plugin_key: &str,
        spec: &PluginSettingSpec,
        resolved: &PluginSettingState,
        raw_value: JsonValue,
        has_events: bool,
    ) {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(worker) = state
            .plugins
            .get(plugin_key)
            .and_then(|r| r.worker.as_ref())
        else {
            return;
        };

        if !spec.on_change.is_empty() {
            if let Err(err) =
                worker.send_command(spec.on_change.clone(), resolved.text_value.clone())
            {
                warn!(
                    plugin = %plugin_key,
                    cmd = %spec.on_change,
                    "Не удалось вызвать on_change команду настройки: {err}"
                );
            }
        }
        if has_events {
            worker.send_event(
                "settings_changed".to_string(),
                json!({
                    "key": spec.key,
                    "value": raw_value,
                    "effective": resolved.text_value,
                    "bool_value": resolved.bool_value,
                }),
            );
        }
    }

    pub fn cancel_task(&self, plugin_id: &str) -> bool {
        let key = plugin_id.trim().to_ascii_lowercase();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(worker) = state.plugins.get(&key).and_then(|r| r.worker.as_ref()) {
            worker.cancel_active_task();
            true
        } else {
            false
        }
    }

    pub fn rescan_and_sync(&self, enabled_ids: &[String]) -> Vec<PluginSnapshot> {
        let _op = self.inner.op_lock.lock().unwrap_or_else(|e| e.into_inner());

        let old_workers: Vec<PluginWorker> = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let old_map = std::mem::take(&mut state.plugins);
            old_map.into_values().filter_map(|r| r.worker).collect()
        };
        for mut worker in old_workers {
            worker.stop();
        }

        let enabled_set: HashSet<String> = enabled_ids
            .iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| !id.is_empty())
            .collect();

        let mut records = BTreeMap::<String, PluginRecord>::new();
        let mut subdirs = collect_plugin_subdirs(&self.inner.plugins_dir);
        subdirs.sort();

        for dir in subdirs {
            let dir_name = dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".to_string());

            if dir_name.starts_with('.') || !dir.join("plugin.toml").exists() {
                continue;
            }

            match load_manifest_from_dir(&dir) {
                Ok(loaded) => {
                    let id = loaded.manifest.id.clone();
                    if records.contains_key(&id) {
                        let synth_id = format!("duplicate:{dir_name}");
                        warn!(id = %id, dir = %dir.display(), "Обнаружен дубликат plugin.id");
                        records.insert(
                            synth_id.clone(),
                            PluginRecord {
                                id: synth_id,
                                dir,
                                loaded: Some(loaded),
                                enabled: false,
                                status: PluginStatus::Error,
                                last_error: Some(format!(
                                    "Дубликат plugin.id '{id}' (конфликт с другим плагином)"
                                )),
                                worker: None,
                            },
                        );
                        continue;
                    }

                    let want_enabled = enabled_set.contains(&id);
                    let mut record = PluginRecord {
                        id: id.clone(),
                        dir,
                        loaded: Some(loaded.clone()),
                        enabled: want_enabled,
                        status: PluginStatus::Disabled,
                        last_error: None,
                        worker: None,
                    };

                    if want_enabled {
                        match self.spawn_worker(loaded) {
                            Ok(worker) => {
                                record.status = PluginStatus::Running;
                                record.worker = Some(worker);
                            }
                            Err(err) => {
                                record.status = PluginStatus::Error;
                                record.last_error = Some(format!("{err:#}"));
                            }
                        }
                    }

                    records.insert(id, record);
                }
                Err(err) => {
                    let synth_id = format!("invalid:{dir_name}");
                    warn!(dir = %dir.display(), "Ошибка манифеста плагина: {err:#}");
                    records.insert(
                        synth_id.clone(),
                        PluginRecord {
                            id: synth_id,
                            dir,
                            loaded: None,
                            enabled: false,
                            status: PluginStatus::Error,
                            last_error: Some(format!("{err:#}")),
                            worker: None,
                        },
                    );
                }
            }
        }

        info!(
            total = records.len(),
            running = records
                .values()
                .filter(|r| r.status == PluginStatus::Running)
                .count(),
            "Каталог плагинов просканирован"
        );

        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.plugins = records;
        build_sorted_snapshots(&state.plugins)
    }

    pub fn set_plugin_enabled(&self, plugin_id: &str, enabled: bool) -> Result<PluginSnapshot> {
        let _op = self.inner.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let key = plugin_id.trim().to_ascii_lowercase();

        let (dir, old_worker) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = state.plugins.get_mut(&key) else {
                bail!("плагин '{plugin_id}' не найден");
            };
            (rec.dir.clone(), rec.worker.take())
        };

        if let Some(mut worker) = old_worker {
            worker.stop();
        }

        if !enabled {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let rec = state
                .plugins
                .get_mut(&key)
                .context("плагин пропал во время отключения")?;
            rec.enabled = false;
            if rec.loaded.is_some() {
                rec.status = PluginStatus::Disabled;
                rec.last_error = None;
            }
            return Ok(rec.snapshot());
        }

        match load_manifest_from_dir(&dir) {
            Ok(loaded) => {
                if loaded.manifest.id != key {
                    let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    let rec = state
                        .plugins
                        .get_mut(&key)
                        .context("плагин пропал во время включения")?;
                    rec.enabled = false;
                    rec.status = PluginStatus::Error;
                    rec.last_error = Some(format!(
                        "plugin.id изменился ('{key}' -> '{}'), пересканируйте каталог",
                        loaded.manifest.id
                    ));
                    return Ok(rec.snapshot());
                }

                let spawn_res = self.spawn_worker(loaded.clone());
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let rec = state
                    .plugins
                    .get_mut(&key)
                    .context("плагин пропал во время включения")?;
                rec.loaded = Some(loaded);
                rec.enabled = true;
                match spawn_res {
                    Ok(worker) => {
                        rec.status = PluginStatus::Running;
                        rec.last_error = None;
                        rec.worker = Some(worker);
                    }
                    Err(err) => {
                        rec.status = PluginStatus::Error;
                        rec.last_error = Some(format!("{err:#}"));
                    }
                }
                Ok(rec.snapshot())
            }
            Err(err) => {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let rec = state
                    .plugins
                    .get_mut(&key)
                    .context("плагин пропал во время включения")?;
                rec.enabled = false;
                rec.loaded = None;
                rec.status = PluginStatus::Error;
                rec.last_error = Some(format!("{err:#}"));
                Ok(rec.snapshot())
            }
        }
    }

    pub fn reload_plugin(&self, plugin_id: &str) -> Result<PluginSnapshot> {
        let _op = self.inner.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let key = plugin_id.trim().to_ascii_lowercase();

        let (dir, was_enabled, old_worker) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = state.plugins.get_mut(&key) else {
                bail!("плагин '{plugin_id}' не найден");
            };
            (rec.dir.clone(), rec.enabled, rec.worker.take())
        };

        if let Some(mut worker) = old_worker {
            worker.stop();
        }

        match load_manifest_from_dir(&dir) {
            Ok(loaded) => {
                if loaded.manifest.id != key {
                    let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    let rec = state
                        .plugins
                        .get_mut(&key)
                        .context("плагин пропал во время reload")?;
                    rec.status = PluginStatus::Error;
                    rec.last_error = Some(format!(
                        "plugin.id изменился ('{key}' -> '{}'), пересканируйте каталог",
                        loaded.manifest.id
                    ));
                    return Ok(rec.snapshot());
                }

                let spawn_res = if was_enabled {
                    Some(self.spawn_worker(loaded.clone()))
                } else {
                    None
                };

                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let rec = state
                    .plugins
                    .get_mut(&key)
                    .context("плагин пропал во время reload")?;
                rec.loaded = Some(loaded);
                match spawn_res {
                    Some(Ok(worker)) => {
                        rec.status = PluginStatus::Running;
                        rec.last_error = None;
                        rec.worker = Some(worker);
                    }
                    Some(Err(err)) => {
                        rec.status = PluginStatus::Error;
                        rec.last_error = Some(format!("{err:#}"));
                    }
                    None => {
                        rec.status = PluginStatus::Disabled;
                        rec.last_error = None;
                    }
                }
                Ok(rec.snapshot())
            }
            Err(err) => {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let rec = state
                    .plugins
                    .get_mut(&key)
                    .context("плагин пропал во время reload")?;
                rec.loaded = None;
                rec.status = PluginStatus::Error;
                rec.last_error = Some(format!("{err:#}"));
                Ok(rec.snapshot())
            }
        }
    }

    pub fn snapshots(&self) -> Vec<PluginSnapshot> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        build_sorted_snapshots(&state.plugins)
    }

    pub fn drain_actions(&self) -> Vec<PluginAction> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Ok(action) = state.action_rx.try_recv() {
            out.push(action);
        }
        out
    }

    pub fn shutdown(&self) {
        self.stop_bus_relay();

        let _op = self.inner.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let workers: Vec<PluginWorker> = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut list = Vec::new();
            for rec in state.plugins.values_mut() {
                if let Some(worker) = rec.worker.take() {
                    list.push(worker);
                }
                if rec.status == PluginStatus::Running {
                    rec.status = PluginStatus::Disabled;
                }
            }
            list
        };
        for mut worker in workers {
            worker.stop();
        }
    }

    fn stop_bus_relay(&self) {
        let relay = self
            .inner
            .bus_relay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut handle) = relay {
            handle.stop();
        }
    }

    fn spawn_worker(&self, loaded: LoadedManifest) -> Result<PluginWorker> {
        PluginWorker::spawn(
            loaded,
            self.inner.registry.clone(),
            self.inner.action_tx.clone(),
            self.inner.shared_assets_dir.clone(),
        )
    }
}

fn collect_plugin_subdirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.push(path);
        }
    }
    out
}

fn build_sorted_snapshots(plugins: &BTreeMap<String, PluginRecord>) -> Vec<PluginSnapshot> {
    let mut list: Vec<PluginSnapshot> = plugins.values().map(PluginRecord::snapshot).collect();
    list.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    list
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use opvs_core::SearchEvent;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opvs_pm_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_plugin(root: &Path, folder: &str, toml: &str, script: &str) -> PathBuf {
        let dir = root.join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plugin.toml"), toml).unwrap();
        fs::write(dir.join("init.lua"), script).unwrap();
        dir
    }

    #[test]
    fn rescan_discovers_plugins_surfaces_broken_manifest_and_duplicates() {
        let root = temp_root("scan");

        write_plugin(
            &root,
            "alpha",
            "id = \"alpha-mod\"\nname = \"Alpha\"\n",
            "opvs.log.info('alpha')",
        );
        write_plugin(
            &root,
            "beta_dup",
            "id = \"alpha-mod\"\nname = \"Alpha Dup\"\n",
            "opvs.log.info('dup')",
        );
        let broken = root.join("broken_dir");
        fs::create_dir_all(&broken).unwrap();
        fs::write(
            broken.join("plugin.toml"),
            "id = \"local\"\nname = \"Reserved\"",
        )
        .unwrap();
        fs::create_dir_all(root.join("empty_folder")).unwrap();

        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg);
        let snaps = mgr.rescan_and_sync(&[]);

        assert_eq!(snaps.len(), 3);
        let alpha = snaps.iter().find(|s| s.id == "alpha-mod").unwrap();
        assert_eq!(alpha.status, PluginStatus::Disabled);
        assert!(alpha.last_error.is_none());

        let dup = snaps
            .iter()
            .find(|s| s.id.starts_with("duplicate:"))
            .unwrap();
        assert_eq!(dup.status, PluginStatus::Error);
        assert!(dup.last_error.as_deref().unwrap().contains("Дубликат"));

        let inv = snaps.iter().find(|s| s.id == "invalid:broken_dir").unwrap();
        assert_eq!(inv.status, PluginStatus::Error);
        assert!(inv.last_error.is_some());

        mgr.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn enable_reload_hot_swaps_script_and_disable_unregisters_provider() {
        let root = temp_root("reload");
        let pdir = write_plugin(
            &root,
            "catalog",
            "id = \"cat-mod\"\nname = \"Catalog\"\npermissions = [\"media_provider\"]\n",
            "opvs.providers.register({ name = \"CatV1\", prefix = \"cat:\", search = function(q) return { { title = `V1:{q}`, url = \"https://example.com/1\" } } end })",
        );

        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg.clone());
        let snaps = mgr.rescan_and_sync(&[]);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].status, PluginStatus::Disabled);
        assert!(reg.active_providers().is_empty());

        let on = mgr.set_plugin_enabled("cat-mod", true).unwrap();
        assert_eq!(on.status, PluginStatus::Running);
        assert_eq!(on.registered_providers, vec!["cat-mod"]);
        assert_eq!(reg.active_providers().len(), 1);

        fs::write(
            pdir.join("init.lua"),
            "opvs.providers.register({ name = \"CatV2\", prefix = \"cat:\", search = function(q) return { { title = `V2:{q}`, url = \"https://example.com/2\" } } end })",
        )
        .unwrap();

        let reloaded = mgr.reload_plugin("cat-mod").unwrap();
        assert_eq!(reloaded.status, PluginStatus::Running);

        let (tx, rx) = mpsc::channel();
        reg.start_search_bg("cat: alpha", None, 5, Duration::from_secs(3), tx);
        let mut title = String::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(3)) {
            match ev {
                SearchEvent::ProviderResult { items, .. } => title = items[0].title.clone(),
                SearchEvent::Completed { .. } => break,
                SearchEvent::ProviderError { error, .. } => panic!("{error}"),
            }
        }
        assert_eq!(title, "V2:alpha");

        let off = mgr.set_plugin_enabled("cat-mod", false).unwrap();
        assert_eq!(off.status, PluginStatus::Disabled);
        assert!(reg.active_providers().is_empty());

        mgr.shutdown();
        reg.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn event_bus_relay_forwards_events_and_shuts_down_cleanly() {
        let root = temp_root("bus");
        write_plugin(
            &root,
            "notifier",
            "id = \"notify-mod\"\nname = \"Notifier\"\npermissions = [\"events\", \"player_control\"]\n",
            "opvs.events.on(\"playback_state\", function(ev) opvs.player.toast(`state={if ev.playing then \"PLAY\" else \"PAUSE\"}`) end)",
        );

        let bus = EventBus::new(16);
        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg);
        mgr.attach_event_bus(&bus);
        let snaps = mgr.rescan_and_sync(&["notify-mod".to_string()]);
        assert_eq!(snaps[0].status, PluginStatus::Running);

        bus.publish(OpvsEvent::PlaybackStateChanged { playing: true });

        let mut received = Vec::new();
        for _ in 0..40 {
            received.extend(mgr.drain_actions());
            if !received.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        assert_eq!(
            received,
            vec![PluginAction::Toast {
                plugin_id: "notify-mod".into(),
                message: "state=PLAY".into(),
            }]
        );

        let t0 = Instant::now();
        mgr.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(2));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invoke_command_and_cancel_task_work_through_manager() {
        let root = temp_root("cmd");
        write_plugin(
            &root,
            "worker",
            "id = \"cmd-mod\"\nname = \"Cmd Mod\"\npermissions = [\"player_control\"]\n",
            "opvs.commands.register(\"run\", function(arg) opvs.tasks.update({ id = \"t1\", title = `Job:{arg}`, progress = 0.5, status = \"running\" }) end)",
        );

        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg);
        mgr.rescan_and_sync(&["cmd-mod".to_string()]);

        mgr.invoke_command("cmd-mod", "run", "hello").unwrap();
        assert!(mgr.cancel_task("cmd-mod"));
        assert!(!mgr.cancel_task("missing-mod"));

        let mut received = Vec::new();
        for _ in 0..40 {
            received.extend(mgr.drain_actions());
            if !received.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(received.iter().any(|a| matches!(
            a,
            PluginAction::TaskUpdate(t) if t.plugin_id == "cmd-mod" && t.title == "Job:hello"
        )));

        mgr.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn declarative_settings_persist_offline_and_notify_running_worker() {
        let root = temp_root("settings");
        write_plugin(
            &root,
            "cfg",
            "id = \"cfg-mod\"\nname = \"Config Mod\"\npermissions = [\"storage\", \"player_control\"]\n[[settings]]\nkey = \"api_base\"\ntype = \"text\"\nlabel = \"Host\"\ndefault = \"https://shikimori.io\"\non_change = \"on_host\"\n[[settings]]\nkey = \"auto_bind\"\ntype = \"toggle\"\nlabel = \"Auto Bind\"\ndefault = true\n[[settings]]\nkey = \"ping_action\"\ntype = \"action\"\nlabel = \"Ping\"\ncommand = \"do_ping\"\n",
            "opvs.commands.register(\"on_host\", function(val) opvs.player.toast(`host={val}`) end)\nopvs.commands.register(\"do_ping\", function() local cur = opvs.storage.get(\"api_base\") or \"default\"; opvs.player.toast(`ping:{cur}`) end)",
        );

        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg);
        let snaps = mgr.rescan_and_sync(&[]);
        assert_eq!(snaps.len(), 1);
        assert!(snaps[0].has_settings());

        let saved_off = mgr
            .set_plugin_setting("cfg-mod", "api_base", json!("https://shiki.one"))
            .unwrap();
        assert_eq!(saved_off.text_value, "https://shiki.one");
        assert!(saved_off.is_set);
        assert!(mgr.trigger_plugin_action("cfg-mod", "ping_action").is_err());

        mgr.set_plugin_enabled("cfg-mod", true).unwrap();
        mgr.trigger_plugin_action("cfg-mod", "ping_action").unwrap();
        let mut toasts = Vec::new();
        for _ in 0..40 {
            for act in mgr.drain_actions() {
                if let PluginAction::Toast { message, .. } = act {
                    toasts.push(message);
                }
            }
            if !toasts.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(toasts, vec!["ping:https://shiki.one"]);

        let reset = mgr.reset_plugin_setting("cfg-mod", "api_base").unwrap();
        assert_eq!(reset.text_value, "https://shikimori.io");
        assert!(!reset.is_set);

        mgr.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shikimori_matches_season_3_instead_of_season_1_and_supports_unmark() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/shikimori");
        let root = temp_root("shiki-s3");
        let dst_dir = root.join("shikimori");
        fs::create_dir_all(&dst_dir).unwrap();
        fs::copy(src_dir.join("plugin.toml"), dst_dir.join("plugin.toml")).unwrap();
        fs::copy(src_dir.join("init.lua"), dst_dir.join("init.lua")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_mock = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_mock);

        let mock_thread = thread::spawn(move || {
            let body = r#"[
                {"id":50001,"name":"Sample Show","russian":"Демо Шоу","url":"/animes/50001","kind":"tv","score":"8.45","episodes":12,"aired_on":"2022-04-09"},
                {"id":50002,"name":"Sample Show Season 2","russian":"Демо Шоу 2","url":"/animes/50002","kind":"tv","score":"8.10","episodes":12,"aired_on":"2023-10-07"},
                {"id":50003,"name":"Sample Show Season 3","russian":"Демо Шоу 3","url":"/animes/50003","kind":"tv","score":"8.30","episodes":13,"aired_on":"2025-10-04"},
                {"id":50004,"name":"Sample Show Movie","russian":"Демо Шоу: Фильм","url":"/animes/50004","kind":"movie","score":"8.20","episodes":1,"aired_on":"2023-12-22"}
            ]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut req_buf = [0u8; 2048];
                        let _ = stream.read(&mut req_buf);
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let bus = EventBus::new(32);
        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg.clone());
        mgr.attach_event_bus(&bus);
        mgr.rescan_and_sync(&["shikimori".to_string()]);
        mgr.invoke_command("shikimori", "set_mirror", &format!("http://{addr}"))
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        let _ = mgr.drain_actions();

        let uri = "media/Sample Show S3/[SubGroup] Sample Show S3 - 01 [1080p].mkv".to_string();
        bus.publish(OpvsEvent::MediaChanged {
            title: "[SubGroup] Sample Show S3 - 01 [1080p]".into(),
            uri: uri.clone(),
            duration: 1440.0,
            is_audio: false,
        });
        bus.publish(OpvsEvent::PlaybackProgress {
            title: "[SubGroup] Sample Show S3 - 01 [1080p]".into(),
            uri,
            position: 1200.0,
            duration: 1440.0,
            is_audio: false,
        });

        let mut got_toast = String::new();
        let mut got_active_pill = false;
        for _ in 0..80 {
            for act in mgr.drain_actions() {
                match act {
                    PluginAction::Toast { message, .. } => got_toast = message,
                    PluginAction::PillUpdate(p) if p.active && p.label == "SH S3·1/13" => {
                        got_active_pill = true;
                    }
                    _ => {}
                }
            }
            if !got_toast.is_empty() && got_active_pill {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(got_toast.contains("Демо Шоу 3") && got_toast.contains("1/13"));
        assert!(got_active_pill);

        mgr.invoke_command("shikimori", "unmark_current", "")
            .unwrap();
        let mut got_unmarked_pill = false;
        for _ in 0..40 {
            for act in mgr.drain_actions() {
                if let PluginAction::PillUpdate(p) = act {
                    if !p.active {
                        got_unmarked_pill = true;
                    }
                }
            }
            if got_unmarked_pill {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(got_unmarked_pill);

        mgr.shutdown();
        reg.shutdown();
        stop_mock.store(true, Ordering::Release);
        let _ = mock_thread.join();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn watched_state_updates_via_custom_event_and_clears_on_disable() {
        let root = temp_root("watched");
        write_plugin(
                    &root,
                    "watch-mod",
                    "id = \"watch-mod\"\nname = \"Watch\"\npermissions = [\"events\", \"player_control\"]\n",
                    r#"
        opvs.events.on("playlist_updated", function(ev)
            opvs.ui.set_watched({
                toggle_command = "toggle_uri",
                uris = { ev.uris[1] }
            })
        end)
        "#,
                );

        let reg = MediaProviderRegistry::new();
        let mgr = PluginManager::new(root.clone(), None, reg);
        mgr.rescan_and_sync(&["watch-mod".to_string()]);
        mgr.emit_custom_event(
            "playlist_updated",
            json!({ "uris": ["D:/Anime/ep01.mkv", "D:/Anime/ep02.mkv"] }),
        );

        let mut got_update = false;
        for _ in 0..40 {
            for act in mgr.drain_actions() {
                if let PluginAction::WatchedUpdate(w) = act {
                    if w.plugin_id == "watch-mod"
                        && w.toggle_command == "toggle_uri"
                        && w.watched_uris == vec!["D:/Anime/ep01.mkv"]
                    {
                        got_update = true;
                    }
                }
            }
            if got_update {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(got_update);

        mgr.set_plugin_enabled("watch-mod", false).unwrap();
        let acts = mgr.drain_actions();
        assert!(acts.iter().any(|a| matches!(
            a,
            PluginAction::WatchedClear { plugin_id } if plugin_id == "watch-mod"
        )));

        mgr.shutdown();
        let _ = fs::remove_dir_all(&root);
    }
}
