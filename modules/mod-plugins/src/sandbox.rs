use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use mlua::{
    Function, Lua, LuaSerdeExt, RegistryKey, Result as LuaResult, Table, Value as LuaValue, VmState,
};
use opvs_core::{MediaProviderRegistry, SearchCancel};
use rand_core::{OsRng, RngCore};
use serde_json::{Map as JsonMap, Value as JsonValue};
use sha2::{Digest, Sha256};
use tracing::{debug, error, info, warn};

use crate::api::{
    validate_http_url, ExecBridge, HttpBridge, HttpRequestSpec, PluginAction, PluginPillMenuItem,
    PluginPillState, PluginTaskState, PluginWatchedState,
};
use crate::manifest::{LoadedManifest, PluginPermission};
use crate::provider_bridge::{
    parse_media_items, parse_provider_info, LuaMediaProvider, ProviderCall, ProviderDispatcher,
};
use crate::storage::PluginStorage;

const MAX_VM_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_SCRIPT_BYTES: u64 = 512 * 1024;
const MAX_EVENT_LISTENERS: usize = 32;
const MAX_PROVIDERS_PER_PLUGIN: usize = 4;
const MAX_COMMANDS_PER_PLUGIN: usize = 32;
const MAX_PILL_MENU_ITEMS: usize = 16;

const INIT_CPU_BUDGET_MS: u64 = 2_500;
const EVENT_CPU_BUDGET_MS: u64 = 600;
const PROVIDER_CPU_BUDGET_MS: u64 = 2_000;
const COMMAND_CPU_BUDGET_MS: u64 = 5_000;
const STREAM_LINE_CPU_BUDGET_MS: u64 = 250;
const STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);

const NO_DEADLINE: u64 = u64::MAX;

#[derive(Debug)]
enum WorkerMsg {
    Event { name: String, payload: JsonValue },
    Command { name: String, arg: String },
    Provider(ProviderCall),
    Shutdown,
}

struct InterruptState {
    epoch: Instant,
    deadline_ms: AtomicU64,
    cancelled: AtomicBool,
    task_cancelled: AtomicBool,
    ticks: AtomicU32,
    active_cancel: Mutex<Option<SearchCancel>>,
}

impl InterruptState {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            deadline_ms: AtomicU64::new(NO_DEADLINE),
            cancelled: AtomicBool::new(false),
            task_cancelled: AtomicBool::new(false),
            ticks: AtomicU32::new(0),
            active_cancel: Mutex::new(None),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn set_budget(&self, budget_ms: u64) {
        self.deadline_ms
            .store(self.now_ms().saturating_add(budget_ms), Ordering::Release);
    }

    fn clear_budget(&self) {
        self.deadline_ms.store(NO_DEADLINE, Ordering::Release);
    }

    /// Ставит CPU-таймер на паузу во время блокирующих хост-вызовов (`http`/`exec`),
    /// чтобы время ожидания сети или скачивания не отбирало CPU-бюджет Luau-скрипта.
    fn pause_budget(&self) -> Option<u64> {
        let dl = self.deadline_ms.swap(NO_DEADLINE, Ordering::AcqRel);
        if dl == NO_DEADLINE {
            None
        } else {
            Some(dl.saturating_sub(self.now_ms()))
        }
    }

    fn resume_budget(&self, remaining_ms: Option<u64>) {
        if let Some(rem) = remaining_ms {
            self.deadline_ms
                .store(self.now_ms().saturating_add(rem.max(50)), Ordering::Release);
        }
    }

    fn set_cancel(&self, cancel: Option<SearchCancel>) {
        let mut guard = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
        *guard = cancel;
    }

    fn current_cancel(&self) -> Option<SearchCancel> {
        self.active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn cancel_task(&self) {
        self.task_cancelled.store(true, Ordering::Release);
    }

    fn clear_task_cancel(&self) {
        self.task_cancelled.store(false, Ordering::Release);
    }

    fn is_task_cancelled(&self) -> bool {
        self.task_cancelled.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire)
    }

    fn request_stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.task_cancelled.store(true, Ordering::Release);
    }

    fn check(&self) -> LuaResult<VmState> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(mlua::Error::RuntimeError(
                "выполнение плагина остановлено".to_string(),
            ));
        }

        let dl = self.deadline_ms.load(Ordering::Acquire);
        if dl != NO_DEADLINE && self.now_ms() >= dl {
            return Err(mlua::Error::RuntimeError(
                "превышен лимит CPU-времени выполнения скрипта".to_string(),
            ));
        }

        // Проверяем кооперативный SearchCancel раз в 64 safe-point, не нагружая цикл мьютексом
        let tick = self.ticks.fetch_add(1, Ordering::Relaxed);
        if tick & 63 == 0 {
            if let Ok(guard) = self.active_cancel.try_lock() {
                if guard.as_ref().map(|c| c.is_cancelled()).unwrap_or(false) {
                    return Err(mlua::Error::RuntimeError(
                        "запрос провайдера отменён".to_string(),
                    ));
                }
            }
        }

        Ok(VmState::Continue)
    }
}

struct BudgetGuard {
    interrupt: Arc<InterruptState>,
}

impl BudgetGuard {
    fn enter(
        interrupt: &Arc<InterruptState>,
        budget_ms: u64,
        cancel: Option<SearchCancel>,
    ) -> Self {
        interrupt.set_cancel(cancel);
        interrupt.set_budget(budget_ms);
        Self {
            interrupt: Arc::clone(interrupt),
        }
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.interrupt.clear_budget();
        self.interrupt.set_cancel(None);
    }
}

struct HostCallPauseGuard {
    interrupt: Arc<InterruptState>,
    remaining_ms: Option<u64>,
}

impl HostCallPauseGuard {
    fn enter(interrupt: &Arc<InterruptState>) -> Self {
        let remaining_ms = interrupt.pause_budget();
        Self {
            interrupt: Arc::clone(interrupt),
            remaining_ms,
        }
    }
}

impl Drop for HostCallPauseGuard {
    fn drop(&mut self) {
        self.interrupt.resume_budget(self.remaining_ms);
    }
}

struct StreamCallbackBudgetGuard {
    interrupt: Arc<InterruptState>,
}

impl StreamCallbackBudgetGuard {
    fn enter(interrupt: &Arc<InterruptState>, budget_ms: u64) -> Self {
        interrupt.set_budget(budget_ms);
        Self {
            interrupt: Arc::clone(interrupt),
        }
    }
}

impl Drop for StreamCallbackBudgetGuard {
    fn drop(&mut self) {
        self.interrupt.clear_budget();
    }
}

struct EventListener {
    event_name: String,
    callback: RegistryKey,
}

struct RegisteredLuaProvider {
    search: Option<RegistryKey>,
    home_feed: Option<RegistryKey>,
}

struct WorkerLocalState {
    listeners: Vec<EventListener>,
    providers: HashMap<String, RegisteredLuaProvider>,
    registered_ids: Vec<String>,
    commands: HashMap<String, RegistryKey>,
}

impl WorkerLocalState {
    fn new() -> Self {
        Self {
            listeners: Vec::new(),
            providers: HashMap::new(),
            registered_ids: Vec::new(),
            commands: HashMap::new(),
        }
    }
}

/// Гарантирует удаление всех провайдеров, пилюли и полоски задач плагина при любом выходе потока.
struct WorkerCleanupGuard {
    plugin_id: String,
    registry: MediaProviderRegistry,
    action_tx: mpsc::Sender<PluginAction>,
    enabled_flag: Arc<AtomicBool>,
    local: Rc<RefCell<WorkerLocalState>>,
}

impl Drop for WorkerCleanupGuard {
    fn drop(&mut self) {
        self.enabled_flag.store(false, Ordering::Release);
        let ids: Vec<String> = self.local.borrow().registered_ids.clone();
        for id in ids {
            self.registry.unregister(&id);
        }
        let _ = self.action_tx.send(PluginAction::TaskClear {
            plugin_id: self.plugin_id.clone(),
            task_id: None,
        });
        let _ = self.action_tx.send(PluginAction::PillClear {
            plugin_id: self.plugin_id.clone(),
        });
        let _ = self.action_tx.send(PluginAction::WatchedClear {
            plugin_id: self.plugin_id.clone(),
        });
    }
}

/// Управляемый экземпляр запущенного Luau-плагина в выделенном потоке.
pub struct PluginWorker {
    id: String,
    tx: mpsc::Sender<WorkerMsg>,
    enabled_flag: Arc<AtomicBool>,
    interrupt: Arc<InterruptState>,
    last_error: Arc<Mutex<Option<String>>>,
    storage: Option<Arc<Mutex<PluginStorage>>>,
    registered_providers: Vec<String>,
    handle: Option<JoinHandle<()>>,
}

impl PluginWorker {
    pub fn spawn(
        loaded: LoadedManifest,
        registry: MediaProviderRegistry,
        action_tx: mpsc::Sender<PluginAction>,
        shared_assets_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let plugin_id = loaded.manifest.id.clone();
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<Vec<String>, String>>(1);

        let enabled_flag = Arc::new(AtomicBool::new(true));
        let interrupt = Arc::new(InterruptState::new());
        let last_error = Arc::new(Mutex::new(None));
        let storage = if loaded.has_permission(PluginPermission::Storage) {
            Some(Arc::new(Mutex::new(PluginStorage::open(&loaded.dir))))
        } else {
            None
        };

        let tx_for_worker = tx.clone();
        let enabled_for_worker = Arc::clone(&enabled_flag);
        let interrupt_for_worker = Arc::clone(&interrupt);
        let err_for_worker = Arc::clone(&last_error);
        let storage_for_worker = storage.clone();
        let thread_name = format!("opvs-plug-{plugin_id}");

        let handle = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                run_worker_thread(
                    loaded,
                    registry,
                    action_tx,
                    shared_assets_dir,
                    storage_for_worker,
                    tx_for_worker,
                    rx,
                    enabled_for_worker,
                    interrupt_for_worker,
                    err_for_worker,
                    init_tx,
                );
            })
            .with_context(|| format!("не удалось создать поток плагина '{plugin_id}'"))?;

        match init_rx.recv_timeout(STARTUP_WAIT_TIMEOUT) {
            Ok(Ok(registered_providers)) => Ok(Self {
                id: plugin_id,
                tx,
                enabled_flag,
                interrupt,
                last_error,
                storage,
                registered_providers,
                handle: Some(handle),
            }),
            Ok(Err(err_msg)) => {
                interrupt.request_stop();
                enabled_flag.store(false, Ordering::Release);
                let _ = handle.join();
                bail!("{err_msg}");
            }
            Err(_) => {
                interrupt.request_stop();
                enabled_flag.store(false, Ordering::Release);
                let _ = tx.send(WorkerMsg::Shutdown);
                let _ = handle.join();
                bail!("таймаут инициализации плагина '{plugin_id}'");
            }
        }
    }

    pub fn send_event(&self, name: String, payload: JsonValue) {
        let _ = self.tx.send(WorkerMsg::Event { name, payload });
    }

    pub fn send_command(&self, name: String, arg: String) -> Result<()> {
        self.tx
            .send(WorkerMsg::Command { name, arg })
            .map_err(|_| anyhow!("воркер плагина '{}' остановлен", self.id))
    }

    /// Единый потокобезопасный доступ к `PluginStorage` запущенного плагина без гонки с диском.
    pub fn storage(&self) -> Option<Arc<Mutex<PluginStorage>>> {
        self.storage.clone()
    }

    /// Немедленно выставляет флаг отмены активной фоновой задачи / потокового exec плагина.
    pub fn cancel_active_task(&self) {
        self.interrupt.cancel_task();
    }

    pub fn registered_providers(&self) -> &[String] {
        &self.registered_providers
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn stop(&mut self) {
        self.enabled_flag.store(false, Ordering::Release);
        self.interrupt.request_stop();
        let _ = self.tx.send(WorkerMsg::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        debug!(plugin = %self.id, "Воркер плагина остановлен");
    }
}

impl Drop for PluginWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn clean_display_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn default_downloads_dir(plugin_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").map(PathBuf::from);

    if let Some(base) = home {
        return base.join("Downloads").join("OPVS");
    }
    plugin_dir.join("downloads")
}

#[allow(clippy::too_many_arguments)]
fn run_worker_thread(
    loaded: LoadedManifest,
    registry: MediaProviderRegistry,
    action_tx: mpsc::Sender<PluginAction>,
    shared_assets_dir: Option<PathBuf>,
    storage: Option<Arc<Mutex<PluginStorage>>>,
    self_tx: mpsc::Sender<WorkerMsg>,
    rx: mpsc::Receiver<WorkerMsg>,
    enabled_flag: Arc<AtomicBool>,
    interrupt: Arc<InterruptState>,
    last_error: Arc<Mutex<Option<String>>>,
    init_tx: mpsc::SyncSender<Result<Vec<String>, String>>,
) {
    let plugin_id = loaded.manifest.id.clone();
    let local = Rc::new(RefCell::new(WorkerLocalState::new()));
    let _cleanup = WorkerCleanupGuard {
        plugin_id: plugin_id.clone(),
        registry: registry.clone(),
        action_tx: action_tx.clone(),
        enabled_flag: Arc::clone(&enabled_flag),
        local: Rc::clone(&local),
    };

    let lua = match init_lua_vm(
        &loaded,
        &registry,
        &action_tx,
        shared_assets_dir.as_deref(),
        storage,
        &self_tx,
        &enabled_flag,
        &interrupt,
        &local,
    ) {
        Ok(vm) => vm,
        Err(err) => {
            let _ = init_tx.send(Err(format!("{err:#}")));
            return;
        }
    };

    // Загружаем и выполняем точку входа под строгим CPU-лимитом
    let init_res = (|| -> Result<Vec<String>> {
        let meta = fs::metadata(&loaded.entry_path)
            .with_context(|| format!("не удалось прочитать {}", loaded.entry_path.display()))?;
        if meta.len() > MAX_SCRIPT_BYTES {
            bail!("скрипт превышает лимит {MAX_SCRIPT_BYTES} байт");
        }
        let source = fs::read_to_string(&loaded.entry_path)
            .with_context(|| format!("ошибка чтения {}", loaded.entry_path.display()))?;

        let _budget = BudgetGuard::enter(&interrupt, INIT_CPU_BUDGET_MS, None);
        lua.load(&source)
            .set_name(format!("@{}/{}", loaded.manifest.id, loaded.manifest.entry))
            .exec()
            .map_err(|e| anyhow!("ошибка запуска скрипта: {e}"))?;

        Ok(local.borrow().registered_ids.clone())
    })();

    match init_res {
        Ok(providers) => {
            info!(
                plugin = %plugin_id,
                providers = ?providers,
                "Luau-плагин инициализирован"
            );
            let _ = init_tx.send(Ok(providers));
        }
        Err(err) => {
            let msg = format!("{err:#}");
            warn!(plugin = %plugin_id, "Ошибка инициализации Luau-плагина: {msg}");
            let _ = init_tx.send(Err(msg));
            return;
        }
    }

    // Основной цикл актора плагина
    while let Ok(msg) = rx.recv() {
        if interrupt.cancelled.load(Ordering::Acquire) {
            break;
        }

        match msg {
            WorkerMsg::Shutdown => break,
            WorkerMsg::Event { name, payload } => {
                if let Err(err) = dispatch_event(&lua, &local, &interrupt, &name, &payload) {
                    let msg = format!("event '{name}': {err}");
                    warn!(plugin = %plugin_id, "{msg}");
                    *last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                }
            }
            WorkerMsg::Command { name, arg } => {
                interrupt.clear_task_cancel();
                if let Err(err) = dispatch_command(&lua, &local, &interrupt, &name, &arg) {
                    let msg = format!("command '{name}': {err}");
                    warn!(plugin = %plugin_id, "{msg}");
                    *last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                }
                interrupt.clear_task_cancel();
            }
            WorkerMsg::Provider(call) => {
                handle_provider_call(&lua, &local, &interrupt, &last_error, &plugin_id, call);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn init_lua_vm(
    loaded: &LoadedManifest,
    registry: &MediaProviderRegistry,
    action_tx: &mpsc::Sender<PluginAction>,
    shared_assets_dir: Option<&Path>,
    storage: Option<Arc<Mutex<PluginStorage>>>,
    self_tx: &mpsc::Sender<WorkerMsg>,
    enabled_flag: &Arc<AtomicBool>,
    interrupt: &Arc<InterruptState>,
    local: &Rc<RefCell<WorkerLocalState>>,
) -> Result<Lua> {
    init_lua_vm_inner(
        loaded,
        registry,
        action_tx,
        shared_assets_dir,
        storage,
        self_tx,
        enabled_flag,
        interrupt,
        local,
    )
    .map_err(|e| anyhow!("ошибка инициализации Luau VM: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn init_lua_vm_inner(
    loaded: &LoadedManifest,
    registry: &MediaProviderRegistry,
    action_tx: &mpsc::Sender<PluginAction>,
    shared_assets_dir: Option<&Path>,
    storage: Option<Arc<Mutex<PluginStorage>>>,
    self_tx: &mpsc::Sender<WorkerMsg>,
    enabled_flag: &Arc<AtomicBool>,
    interrupt: &Arc<InterruptState>,
    local: &Rc<RefCell<WorkerLocalState>>,
) -> LuaResult<Lua> {
    let lua = Lua::new();
    lua.set_memory_limit(MAX_VM_MEMORY_BYTES)?;

    let opvs = lua.create_table()?;

    // 1. opvs.plugin (метаданные текущего плагина и безопасные пути)
    let plugin_meta = lua.create_table()?;
    plugin_meta.set("id", loaded.manifest.id.as_str())?;
    plugin_meta.set("name", loaded.manifest.name.as_str())?;
    plugin_meta.set("version", loaded.manifest.version.as_str())?;
    plugin_meta.set("author", loaded.manifest.author.as_str())?;
    plugin_meta.set("dir", clean_display_path(&loaded.dir))?;
    plugin_meta.set(
        "downloads_dir",
        clean_display_path(&default_downloads_dir(&loaded.dir)),
    )?;
    plugin_meta.set_readonly(true);
    opvs.set("plugin", plugin_meta)?;

    // 2. opvs.log (всегда доступно)
    let log_tbl = build_log_table(&lua, &loaded.manifest.id)?;
    log_tbl.set_readonly(true);
    opvs.set("log", log_tbl)?;

    // 3. opvs.json (всегда доступно)
    let json_tbl = build_json_table(&lua)?;
    json_tbl.set_readonly(true);
    opvs.set("json", json_tbl)?;

    // 4. opvs.crypto (чистые крипто-хелперы для OAuth2 PKCE: всегда доступно)
    let crypto_tbl = build_crypto_table(&lua)?;
    crypto_tbl.set_readonly(true);
    opvs.set("crypto", crypto_tbl)?;

    // 5. opvs.events (право events)
    let events_tbl = build_events_table(&lua, loaded, local)?;
    events_tbl.set_readonly(true);
    opvs.set("events", events_tbl)?;

    // 6. opvs.providers (право media_provider)
    let providers_tbl =
        build_providers_table(&lua, loaded, registry, self_tx, enabled_flag, local)?;
    providers_tbl.set_readonly(true);
    opvs.set("providers", providers_tbl)?;

    // 7. opvs.commands (регистрация фоновых команд плагина для Омнибокса и UI)
    let commands_tbl = build_commands_table(&lua, local)?;
    commands_tbl.set_readonly(true);
    opvs.set("commands", commands_tbl)?;

    // 8. opvs.player (право player_control)
    let player_tbl = build_player_table(&lua, loaded, action_tx)?;
    player_tbl.set_readonly(true);
    opvs.set("player", player_tbl)?;

    // 9. opvs.ui (динамическая пилюля + Win32-меню в PlayerBar, право player_control)
    let ui_tbl = build_ui_table(&lua, loaded, action_tx)?;
    ui_tbl.set_readonly(true);
    opvs.set("ui", ui_tbl)?;

    // 10. opvs.tasks (универсальная полоска прогресса под TopBar, право player_control)
    let tasks_tbl = build_tasks_table(&lua, loaded, action_tx, interrupt)?;
    tasks_tbl.set_readonly(true);
    opvs.set("tasks", tasks_tbl)?;

    // 11. opvs.storage (право storage)
    let storage_tbl = build_storage_table(&lua, loaded, storage, action_tx)?;
    storage_tbl.set_readonly(true);
    opvs.set("storage", storage_tbl)?;

    // 12. opvs.http (право http)
    let http_tbl = build_http_table(&lua, loaded, interrupt)?;
    http_tbl.set_readonly(true);
    opvs.set("http", http_tbl)?;

    // 13. opvs.exec (право exec_local)
    let exec_tbl = build_exec_table(&lua, loaded, shared_assets_dir, interrupt)?;
    exec_tbl.set_readonly(true);
    opvs.set("exec", exec_tbl)?;

    opvs.set_readonly(true);
    lua.globals().set("opvs", opvs)?;

    // Включаем песочницу Luau (замораживает стандартные библиотеки и включает safeenv)
    lua.sandbox(true)?;

    let int_cb = Arc::clone(interrupt);
    lua.set_interrupt(move |_lua| int_cb.check());

    Ok(lua)
}

fn require_perm(loaded: &LoadedManifest, perm: PluginPermission) -> LuaResult<()> {
    if loaded.has_permission(perm) {
        Ok(())
    } else {
        Err(mlua::Error::RuntimeError(format!(
            "плагину '{}' не выдано право '{}' в plugin.toml",
            loaded.manifest.id,
            perm.as_str()
        )))
    }
}

fn build_log_table(lua: &Lua, plugin_id: &str) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    let id_info = plugin_id.to_string();
    tbl.set(
        "info",
        lua.create_function(move |_, msg: String| {
            info!(plugin = %id_info, "{msg}");
            Ok(())
        })?,
    )?;

    let id_warn = plugin_id.to_string();
    tbl.set(
        "warn",
        lua.create_function(move |_, msg: String| {
            warn!(plugin = %id_warn, "{msg}");
            Ok(())
        })?,
    )?;

    let id_err = plugin_id.to_string();
    tbl.set(
        "error",
        lua.create_function(move |_, msg: String| {
            error!(plugin = %id_err, "{msg}");
            Ok(())
        })?,
    )?;

    let id_dbg = plugin_id.to_string();
    tbl.set(
        "debug",
        lua.create_function(move |_, msg: String| {
            debug!(plugin = %id_dbg, "{msg}");
            Ok(())
        })?,
    )?;

    Ok(tbl)
}

fn build_json_table(lua: &Lua) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    tbl.set(
        "encode",
        lua.create_function(|lua, val: LuaValue| {
            let json_val: JsonValue = lua.from_value(val)?;
            serde_json::to_string(&json_val)
                .map_err(|e| mlua::Error::RuntimeError(format!("json.encode: {e}")))
        })?,
    )?;

    tbl.set(
        "decode",
        lua.create_function(|lua, raw: String| {
            if raw.len() > 2 * 1024 * 1024 {
                return Err(mlua::Error::RuntimeError(
                    "json.decode: входная строка превышает 2 МБ".into(),
                ));
            }
            let json_val: JsonValue = serde_json::from_str(&raw)
                .map_err(|e| mlua::Error::RuntimeError(format!("json.decode: {e}")))?;
            lua.to_value(&json_val)
        })?,
    )?;

    Ok(tbl)
}

fn build_crypto_table(lua: &Lua) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    tbl.set(
        "random_b64url",
        lua.create_function(|_, byte_len: Option<usize>| {
            let len = byte_len.unwrap_or(32).clamp(16, 96);
            let mut buf = vec![0u8; len];
            OsRng.fill_bytes(&mut buf);
            Ok(URL_SAFE_NO_PAD.encode(buf))
        })?,
    )?;

    tbl.set(
        "sha256_b64url",
        lua.create_function(|_, input: String| {
            if input.len() > 64 * 1024 {
                return Err(mlua::Error::RuntimeError(
                    "crypto.sha256_b64url: вход превышает 64 КБ".into(),
                ));
            }
            let digest = Sha256::digest(input.as_bytes());
            Ok(URL_SAFE_NO_PAD.encode(digest))
        })?,
    )?;

    Ok(tbl)
}

fn build_events_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    local: &Rc<RefCell<WorkerLocalState>>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    let loaded_clone = loaded.clone();
    let local_clone = Rc::clone(local);

    tbl.set(
        "on",
        lua.create_function(move |lua, (event_name, func): (String, Function)| {
            require_perm(&loaded_clone, PluginPermission::Events)?;
            let clean = event_name.trim().to_ascii_lowercase();
            if clean.is_empty() || clean.len() > 64 {
                return Err(mlua::Error::RuntimeError(
                    "events.on: некорректное имя события".into(),
                ));
            }
            let mut st = local_clone.borrow_mut();
            if st.listeners.len() >= MAX_EVENT_LISTENERS {
                return Err(mlua::Error::RuntimeError(format!(
                    "events.on: превышен лимит подписчиков ({MAX_EVENT_LISTENERS})"
                )));
            }
            let key = lua.create_registry_value(func)?;
            st.listeners.push(EventListener {
                event_name: clean,
                callback: key,
            });
            Ok(())
        })?,
    )?;

    Ok(tbl)
}

fn build_commands_table(lua: &Lua, local: &Rc<RefCell<WorkerLocalState>>) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    let local_clone = Rc::clone(local);

    tbl.set(
        "register",
        lua.create_function(move |lua, (name, func): (String, Function)| {
            let clean = name.trim().to_ascii_lowercase();
            if clean.is_empty()
                || clean.len() > 64
                || !clean.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
                })
            {
                return Err(mlua::Error::RuntimeError(
                    "commands.register: имя команды допускает только [a-z0-9_.-] (1..64)".into(),
                ));
            }
            let mut st = local_clone.borrow_mut();
            if !st.commands.contains_key(&clean) && st.commands.len() >= MAX_COMMANDS_PER_PLUGIN {
                return Err(mlua::Error::RuntimeError(format!(
                    "commands.register: превышен лимит команд ({MAX_COMMANDS_PER_PLUGIN})"
                )));
            }
            let key = lua.create_registry_value(func)?;
            st.commands.insert(clean, key);
            Ok(())
        })?,
    )?;

    Ok(tbl)
}

fn extract_provider_meta_json(spec: &Table) -> LuaResult<JsonValue> {
    let mut map = JsonMap::new();
    for key in [
        "id",
        "name",
        "name_ru",
        "name_en",
        "prefix",
        "icon_id",
        "placeholder",
        "placeholder_ru",
        "placeholder_en",
    ] {
        if let Ok(Some(val)) = spec.get::<Option<String>>(key) {
            map.insert(key.to_string(), JsonValue::String(val));
        }
    }
    if let Ok(Some(prio)) = spec.get::<Option<u64>>("priority") {
        map.insert("priority".to_string(), JsonValue::from(prio));
    }
    if let Ok(Some(is_local)) = spec.get::<Option<bool>>("is_local") {
        map.insert("is_local".to_string(), JsonValue::Bool(is_local));
    }
    if let Ok(Some(explicit_only)) = spec.get::<Option<bool>>("explicit_only") {
        map.insert("explicit_only".to_string(), JsonValue::Bool(explicit_only));
    }
    Ok(JsonValue::Object(map))
}

fn build_providers_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    registry: &MediaProviderRegistry,
    self_tx: &mpsc::Sender<WorkerMsg>,
    enabled_flag: &Arc<AtomicBool>,
    local: &Rc<RefCell<WorkerLocalState>>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    let loaded_clone = loaded.clone();
    let registry_clone = registry.clone();
    let tx_clone = self_tx.clone();
    let enabled_clone = Arc::clone(enabled_flag);
    let local_clone = Rc::clone(local);

    tbl.set(
        "register",
        lua.create_function(move |lua, spec: Table| {
            require_perm(&loaded_clone, PluginPermission::MediaProvider)?;

            let search_fn: Option<Function> = spec.get("search")?;
            let home_fn: Option<Function> = spec.get("home_feed")?;
            if search_fn.is_none() && home_fn.is_none() {
                return Err(mlua::Error::RuntimeError(
                    "providers.register: нужно указать функцию search и/или home_feed".into(),
                ));
            }

            let meta_json = extract_provider_meta_json(&spec)?;
            let info = parse_provider_info(
                &loaded_clone.manifest.id,
                &meta_json,
                search_fn.is_some(),
                home_fn.is_some(),
            )
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;

            {
                            let st = local_clone.borrow();
                            if !st.providers.contains_key(&info.id) {
                                if st.providers.len() >= MAX_PROVIDERS_PER_PLUGIN {
                                    return Err(mlua::Error::RuntimeError(format!(
                                        "providers.register: лимит провайдеров на плагин ({MAX_PROVIDERS_PER_PLUGIN})"
                                    )));
                                }
                                if registry_clone
                                    .active_providers()
                                    .iter()
                                    .any(|p| p.id == info.id)
                                {
                                    return Err(mlua::Error::RuntimeError(format!(
                                        "providers.register: провайдер '{}' уже зарегистрирован другим модулем",
                                        info.id
                                    )));
                                }
                            }
                        }

            let search_key = match search_fn {
                Some(f) => Some(lua.create_registry_value(f)?),
                None => None,
            };
            let home_key = match home_fn {
                Some(f) => Some(lua.create_registry_value(f)?),
                None => None,
            };

            let provider_id = info.id.clone();
            let send_tx = tx_clone.clone();
            let dispatch: ProviderDispatcher = Arc::new(move |call| {
                send_tx
                    .send(WorkerMsg::Provider(call))
                    .map_err(|_| anyhow!("воркер плагина остановлен"))
            });

            let bridge = LuaMediaProvider::new(info, Arc::clone(&enabled_clone), dispatch);
            registry_clone.register(Arc::new(bridge));

            let mut st = local_clone.borrow_mut();
            st.providers.insert(
                provider_id.clone(),
                RegisteredLuaProvider {
                    search: search_key,
                    home_feed: home_key,
                },
            );
            if !st.registered_ids.iter().any(|id| id == &provider_id) {
                st.registered_ids.push(provider_id.clone());
            }

            Ok(provider_id)
        })?,
    )?;

    Ok(tbl)
}

fn build_player_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    action_tx: &mpsc::Sender<PluginAction>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    let l1 = loaded.clone();
    let tx1 = action_tx.clone();
    tbl.set(
        "play",
        lua.create_function(move |_, uri: String| {
            require_perm(&l1, PluginPermission::PlayerControl)?;
            let trimmed = uri.trim();
            if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(|c| c.is_control())
            {
                return Err(mlua::Error::RuntimeError(
                    "player.play: некорректный URI".into(),
                ));
            }
            let _ = tx1.send(PluginAction::PlayNative {
                plugin_id: l1.manifest.id.clone(),
                uri: trimmed.to_string(),
            });
            Ok(())
        })?,
    )?;

    let l2 = loaded.clone();
    let tx2 = action_tx.clone();
    tbl.set(
        "open_web",
        lua.create_function(move |_, url: String| {
            require_perm(&l2, PluginPermission::PlayerControl)?;
            let clean = validate_http_url(&url)
                .map_err(|e| mlua::Error::RuntimeError(format!("player.open_web: {e}")))?;
            let _ = tx2.send(PluginAction::OpenWeb {
                plugin_id: l2.manifest.id.clone(),
                url: clean,
            });
            Ok(())
        })?,
    )?;

    let l3 = loaded.clone();
    let tx3 = action_tx.clone();
    tbl.set(
        "toggle_pause",
        lua.create_function(move |_, ()| {
            require_perm(&l3, PluginPermission::PlayerControl)?;
            let _ = tx3.send(PluginAction::TogglePlayPause {
                plugin_id: l3.manifest.id.clone(),
            });
            Ok(())
        })?,
    )?;

    let l4 = loaded.clone();
    let tx4 = action_tx.clone();
    tbl.set(
        "toast",
        lua.create_function(move |_, message: String| {
            require_perm(&l4, PluginPermission::PlayerControl)?;
            let clean: String = message.trim().chars().take(240).collect();
            if !clean.is_empty() {
                let _ = tx4.send(PluginAction::Toast {
                    plugin_id: l4.manifest.id.clone(),
                    message: clean,
                });
            }
            Ok(())
        })?,
    )?;

    let l5 = loaded.clone();
    let tx5 = action_tx.clone();
    tbl.set(
        "open_path",
        lua.create_function(move |_, path: String| {
            require_perm(&l5, PluginPermission::PlayerControl)?;
            let trimmed = path.trim();
            if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(|c| c.is_control())
            {
                return Err(mlua::Error::RuntimeError(
                    "player.open_path: некорректный путь".into(),
                ));
            }
            let _ = tx5.send(PluginAction::OpenPath {
                plugin_id: l5.manifest.id.clone(),
                path: trimmed.to_string(),
            });
            Ok(())
        })?,
    )?;

    let l6 = loaded.clone();
    let tx6 = action_tx.clone();
    tbl.set(
        "open_omnibox",
        lua.create_function(move |_, query: String| {
            require_perm(&l6, PluginPermission::PlayerControl)?;
            let clean: String = query
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
            if clean.is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "player.open_omnibox: пустой запрос".into(),
                ));
            }
            let _ = tx6.send(PluginAction::OpenOmnibox {
                plugin_id: l6.manifest.id.clone(),
                query: clean,
            });
            Ok(())
        })?,
    )?;

    Ok(tbl)
}

fn build_ui_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    action_tx: &mpsc::Sender<PluginAction>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    let l1 = loaded.clone();
    let tx1 = action_tx.clone();
    tbl.set(
        "set_pill",
        lua.create_function(move |_, spec: Table| {
            require_perm(&l1, PluginPermission::PlayerControl)?;

            let label: String = spec
                .get::<Option<String>>("label")?
                .map(|s| {
                    s.trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(32)
                        .collect()
                })
                .unwrap_or_default();
            if label.is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "ui.set_pill: label не может быть пустым".into(),
                ));
            }

            let icon: String = spec
                .get::<Option<String>>("icon")?
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "check".to_string());

            let active = spec.get::<Option<bool>>("active")?.unwrap_or(false);

            let mut menu = Vec::new();
            if let Some(menu_tbl) = spec.get::<Option<Table>>("menu")? {
                for entry in menu_tbl.sequence_values::<Table>() {
                    if menu.len() >= MAX_PILL_MENU_ITEMS {
                        break;
                    }
                    let row = entry?;
                    let is_sep = row.get::<Option<bool>>("separator")?.unwrap_or(false);
                    if is_sep {
                        menu.push(PluginPillMenuItem {
                            label: String::new(),
                            command: String::new(),
                            arg: String::new(),
                            checked: false,
                            enabled: false,
                            separator: true,
                        });
                        continue;
                    }

                    let item_label: String = row
                        .get::<Option<String>>("label")?
                        .map(|s| {
                            s.trim()
                                .chars()
                                .filter(|c| !c.is_control())
                                .take(100)
                                .collect()
                        })
                        .unwrap_or_default();
                    if item_label.is_empty() {
                        continue;
                    }

                    let command: String = row
                        .get::<Option<String>>("command")?
                        .map(|s| s.trim().to_ascii_lowercase().chars().take(64).collect())
                        .unwrap_or_default();
                    let arg: String = row
                        .get::<Option<String>>("arg")?
                        .map(|s| s.chars().take(4096).collect())
                        .unwrap_or_default();
                    let checked = row.get::<Option<bool>>("checked")?.unwrap_or(false);
                    let enabled = row
                        .get::<Option<bool>>("enabled")?
                        .unwrap_or(!command.is_empty());

                    menu.push(PluginPillMenuItem {
                        label: item_label,
                        command,
                        arg,
                        checked,
                        enabled,
                        separator: false,
                    });
                }
            }

            let _ = tx1.send(PluginAction::PillUpdate(PluginPillState {
                plugin_id: l1.manifest.id.clone(),
                label,
                icon,
                active,
                menu,
            }));
            Ok(())
        })?,
    )?;

    let l2 = loaded.clone();
    let tx2 = action_tx.clone();
    tbl.set(
        "clear_pill",
        lua.create_function(move |_, ()| {
            require_perm(&l2, PluginPermission::PlayerControl)?;
            let _ = tx2.send(PluginAction::PillClear {
                plugin_id: l2.manifest.id.clone(),
            });
            Ok(())
        })?,
    )?;

    let l3 = loaded.clone();
    let tx3 = action_tx.clone();
    tbl.set(
        "set_watched",
        lua.create_function(move |_, spec: Table| {
            require_perm(&l3, PluginPermission::PlayerControl)?;

            let toggle_command: String = spec
                .get::<Option<String>>("toggle_command")?
                .map(|s| s.trim().to_ascii_lowercase().chars().take(64).collect())
                .unwrap_or_default();

            let mut watched_uris = Vec::new();
            if let Some(uris_tbl) = spec.get::<Option<Table>>("uris")? {
                for entry in uris_tbl.sequence_values::<String>() {
                    if watched_uris.len() >= 2000 {
                        break;
                    }
                    let raw = entry?;
                    let clean = raw.trim();
                    if !clean.is_empty()
                        && clean.len() <= 4096
                        && !clean.chars().any(|c| c.is_control())
                    {
                        watched_uris.push(clean.to_string());
                    }
                }
            }

            let _ = tx3.send(PluginAction::WatchedUpdate(PluginWatchedState {
                plugin_id: l3.manifest.id.clone(),
                toggle_command,
                watched_uris,
            }));
            Ok(())
        })?,
    )?;

    let l4 = loaded.clone();
    let tx4 = action_tx.clone();
    tbl.set(
        "clear_watched",
        lua.create_function(move |_, ()| {
            require_perm(&l4, PluginPermission::PlayerControl)?;
            let _ = tx4.send(PluginAction::WatchedClear {
                plugin_id: l4.manifest.id.clone(),
            });
            Ok(())
        })?,
    )?;

    Ok(tbl)
}

fn build_tasks_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    action_tx: &mpsc::Sender<PluginAction>,
    interrupt: &Arc<InterruptState>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    let l1 = loaded.clone();
    let tx1 = action_tx.clone();
    tbl.set(
        "update",
        lua.create_function(move |_, spec: Table| {
            require_perm(&l1, PluginPermission::PlayerControl)?;

            let task_id: String = spec
                .get::<Option<String>>("id")?
                .map(|s| s.trim().chars().take(64).collect())
                .filter(|s: &String| !s.is_empty())
                .unwrap_or_else(|| "default".to_string());

            let title: String = spec
                .get::<Option<String>>("title")?
                .map(|s| s.trim().chars().take(160).collect())
                .unwrap_or_default();

            let detail: String = spec
                .get::<Option<String>>("detail")?
                .map(|s| s.trim().chars().take(240).collect())
                .unwrap_or_default();

            let raw_progress = spec.get::<Option<f32>>("progress")?.unwrap_or(-1.0);
            let progress = if raw_progress.is_finite() && raw_progress >= 0.0 {
                raw_progress.clamp(0.0, 1.0)
            } else {
                -1.0
            };

            let status = match spec
                .get::<Option<String>>("status")?
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("done") => "done",
                Some("error") => "error",
                Some("cancelled") => "cancelled",
                _ => "running",
            }
            .to_string();

            let can_cancel = spec
                .get::<Option<bool>>("can_cancel")?
                .unwrap_or(status == "running");

            let result_path = spec
                .get::<Option<String>>("result_path")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(|c| c.is_control()));

            let _ = tx1.send(PluginAction::TaskUpdate(PluginTaskState {
                plugin_id: l1.manifest.id.clone(),
                task_id,
                title,
                detail,
                progress,
                status,
                can_cancel,
                result_path,
            }));
            Ok(())
        })?,
    )?;

    let l2 = loaded.clone();
    let tx2 = action_tx.clone();
    tbl.set(
        "clear",
        lua.create_function(move |_, task_id: Option<String>| {
            require_perm(&l2, PluginPermission::PlayerControl)?;
            let clean = task_id
                .map(|s| s.trim().chars().take(64).collect::<String>())
                .filter(|s| !s.is_empty());
            let _ = tx2.send(PluginAction::TaskClear {
                plugin_id: l2.manifest.id.clone(),
                task_id: clean,
            });
            Ok(())
        })?,
    )?;

    let i3 = Arc::clone(interrupt);
    tbl.set(
        "is_cancelled",
        lua.create_function(move |_, ()| Ok(i3.is_task_cancelled()))?,
    )?;

    Ok(tbl)
}

fn build_storage_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    storage: Option<Arc<Mutex<PluginStorage>>>,
    action_tx: &mpsc::Sender<PluginAction>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;

    let l1 = loaded.clone();
    let s1 = storage.clone();
    tbl.set(
        "get",
        lua.create_function(move |lua, key: String| {
            require_perm(&l1, PluginPermission::Storage)?;
            let val_opt = {
                let st = s1
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.get(&key).cloned()
            };
            match val_opt {
                Some(val) => lua.to_value(&val),
                None => Ok(LuaValue::Nil),
            }
        })?,
    )?;

    let l2 = loaded.clone();
    let s2 = storage.clone();
    let tx2 = action_tx.clone();
    tbl.set(
        "set",
        lua.create_function(move |lua, (key, val): (String, LuaValue)| {
            require_perm(&l2, PluginPermission::Storage)?;
            let json_val: JsonValue = lua.from_value(val)?;
            {
                let mut st = s2
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.set(&key, json_val)
                    .map_err(|e| mlua::Error::RuntimeError(format!("storage.set: {e}")))?;
            }
            if l2.manifest.find_setting(&key).is_some() {
                let _ = tx2.send(PluginAction::SettingsDirty {
                    plugin_id: l2.manifest.id.clone(),
                });
            }
            Ok(())
        })?,
    )?;

    let l3 = loaded.clone();
    let s3 = storage.clone();
    let tx3 = action_tx.clone();
    tbl.set(
        "remove",
        lua.create_function(move |_, key: String| {
            require_perm(&l3, PluginPermission::Storage)?;
            let removed = {
                let mut st = s3
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.remove(&key)
                    .map_err(|e| mlua::Error::RuntimeError(format!("storage.remove: {e}")))?
            };
            if removed && l3.manifest.find_setting(&key).is_some() {
                let _ = tx3.send(PluginAction::SettingsDirty {
                    plugin_id: l3.manifest.id.clone(),
                });
            }
            Ok(removed)
        })?,
    )?;

    let l4 = loaded.clone();
    let s4 = storage.clone();
    tbl.set(
        "keys",
        lua.create_function(move |lua, ()| {
            require_perm(&l4, PluginPermission::Storage)?;
            let keys = {
                let st = s4
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.keys()
            };
            lua.to_value(&keys)
        })?,
    )?;

    let l5 = loaded.clone();
    let s5 = storage;
    let tx5 = action_tx.clone();
    tbl.set(
        "clear",
        lua.create_function(move |_, ()| {
            require_perm(&l5, PluginPermission::Storage)?;
            {
                let mut st = s5
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.clear()
                    .map_err(|e| mlua::Error::RuntimeError(format!("storage.clear: {e}")))?;
            }
            if !l5.manifest.settings.is_empty() {
                let _ = tx5.send(PluginAction::SettingsDirty {
                    plugin_id: l5.manifest.id.clone(),
                });
            }
            Ok(())
        })?,
    )?;

    Ok(tbl)
}

fn parse_http_headers(opts: Option<&Table>) -> LuaResult<BTreeMap<String, String>> {
    let mut headers = BTreeMap::new();
    let Some(tbl) = opts else {
        return Ok(headers);
    };
    if let Ok(Some(hdr_tbl)) = tbl.get::<Option<Table>>("headers") {
        for pair in hdr_tbl.pairs::<String, String>() {
            let (k, v) = pair?;
            headers.insert(k, v);
        }
    }
    Ok(headers)
}

fn build_http_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    interrupt: &Arc<InterruptState>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    let bridge = if loaded.has_permission(PluginPermission::Http) {
        let client =
            HttpBridge::new().map_err(|e| mlua::Error::RuntimeError(format!("http init: {e}")))?;
        Some(Rc::new(client))
    } else {
        None
    };

    let l1 = loaded.clone();
    let b1 = bridge.clone();
    let i1 = Arc::clone(interrupt);
    tbl.set(
        "get",
        lua.create_function(move |lua, (url, opts): (String, Option<Table>)| {
            require_perm(&l1, PluginPermission::Http)?;
            let headers = parse_http_headers(opts.as_ref())?;
            let timeout_ms = opts
                .as_ref()
                .and_then(|t| t.get::<Option<u64>>("timeout_ms").ok().flatten())
                .unwrap_or(0);
            let _pause = HostCallPauseGuard::enter(&i1);
            let resp = b1
                .as_ref()
                .unwrap()
                .request(HttpRequestSpec {
                    method: "GET".to_string(),
                    url,
                    headers,
                    body: None,
                    timeout_ms,
                })
                .map_err(|e| mlua::Error::RuntimeError(format!("http.get: {e}")))?;
            lua.to_value(&resp)
        })?,
    )?;

    let l2 = loaded.clone();
    let b2 = bridge.clone();
    let i2 = Arc::clone(interrupt);
    tbl.set(
        "post",
        lua.create_function(
            move |lua, (url, body, opts): (String, Option<String>, Option<Table>)| {
                require_perm(&l2, PluginPermission::Http)?;
                let headers = parse_http_headers(opts.as_ref())?;
                let timeout_ms = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<u64>>("timeout_ms").ok().flatten())
                    .unwrap_or(0);
                let _pause = HostCallPauseGuard::enter(&i2);
                let resp = b2
                    .as_ref()
                    .unwrap()
                    .request(HttpRequestSpec {
                        method: "POST".to_string(),
                        url,
                        headers,
                        body,
                        timeout_ms,
                    })
                    .map_err(|e| mlua::Error::RuntimeError(format!("http.post: {e}")))?;
                lua.to_value(&resp)
            },
        )?,
    )?;

    let l3 = loaded.clone();
    let b3 = bridge;
    let i3 = Arc::clone(interrupt);
    tbl.set(
        "request",
        lua.create_function(move |lua, opts: Table| {
            require_perm(&l3, PluginPermission::Http)?;
            let method = opts
                .get::<Option<String>>("method")?
                .unwrap_or_else(|| "GET".to_string());
            let url: String = opts.get("url")?;
            let headers = parse_http_headers(Some(&opts))?;
            let body: Option<String> = opts.get("body")?;
            let timeout_ms = opts.get::<Option<u64>>("timeout_ms")?.unwrap_or(0);
            let _pause = HostCallPauseGuard::enter(&i3);
            let resp = b3
                .as_ref()
                .unwrap()
                .request(HttpRequestSpec {
                    method,
                    url,
                    headers,
                    body,
                    timeout_ms,
                })
                .map_err(|e| mlua::Error::RuntimeError(format!("http.request: {e}")))?;
            lua.to_value(&resp)
        })?,
    )?;

    Ok(tbl)
}

fn build_exec_table(
    lua: &Lua,
    loaded: &LoadedManifest,
    shared_assets_dir: Option<&Path>,
    interrupt: &Arc<InterruptState>,
) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    let bridge = ExecBridge::new(&loaded.dir, shared_assets_dir);

    let l1 = loaded.clone();
    let b1 = bridge.clone();
    let i1 = Arc::clone(interrupt);
    tbl.set(
        "run",
        lua.create_function(
            move |lua, (bin, args, opts): (String, Option<Vec<String>>, Option<Table>)| {
                require_perm(&l1, PluginPermission::ExecLocal)?;
                let arg_list = args.unwrap_or_default();
                let timeout_ms = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<u64>>("timeout_ms").ok().flatten())
                    .unwrap_or(0);
                let cancel = i1.current_cancel();
                let _pause = HostCallPauseGuard::enter(&i1);
                let out = b1
                    .run(
                        &l1,
                        &bin,
                        &arg_list,
                        timeout_ms,
                        cancel.as_ref(),
                        &[&i1.cancelled, &i1.task_cancelled],
                    )
                    .map_err(|e| mlua::Error::RuntimeError(format!("exec.run: {e}")))?;
                lua.to_value(&out)
            },
        )?,
    )?;

    let l2 = loaded.clone();
    let b2 = bridge.clone();
    tbl.set(
        "has_bin",
        lua.create_function(move |_, bin: String| {
            require_perm(&l2, PluginPermission::ExecLocal)?;
            Ok(b2.has_binary(&l2, &bin))
        })?,
    )?;

    let l3 = loaded.clone();
    let b3 = bridge;
    let i3 = Arc::clone(interrupt);
    tbl.set(
        "run_stream",
        lua.create_function(
            move |lua,
                  (bin, args, on_line, opts): (
                String,
                Option<Vec<String>>,
                Option<Function>,
                Option<Table>,
            )| {
                require_perm(&l3, PluginPermission::ExecLocal)?;
                let arg_list = args.unwrap_or_default();
                let timeout_ms = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<u64>>("timeout_ms").ok().flatten())
                    .unwrap_or(0);

                let _pause = HostCallPauseGuard::enter(&i3);
                let mut cb_err: Option<String> = None;

                let res = b3.run_streaming(
                    &l3,
                    &bin,
                    &arg_list,
                    timeout_ms,
                    &[&i3.cancelled, &i3.task_cancelled],
                    |line| {
                        if cb_err.is_some() || i3.is_task_cancelled() {
                            return;
                        }
                        if let Some(ref func) = on_line {
                            let _line_budget =
                                StreamCallbackBudgetGuard::enter(&i3, STREAM_LINE_CPU_BUDGET_MS);
                            if let Err(err) = func.call::<()>(line) {
                                cb_err = Some(err.to_string());
                                i3.cancel_task();
                            }
                        }
                    },
                );

                if let Some(err) = cb_err {
                    return Err(mlua::Error::RuntimeError(format!(
                        "exec.run_stream on_line: {err}"
                    )));
                }

                match res {
                    Ok(out) => {
                        let out_tbl = lua.create_table()?;
                        out_tbl.set("code", out.code)?;
                        out_tbl.set("ok", out.ok)?;
                        out_tbl.set("cancelled", false)?;
                        out_tbl.set("stdout", out.stdout)?;
                        out_tbl.set("stderr", out.stderr)?;
                        out_tbl.set("truncated", out.truncated)?;
                        Ok(out_tbl)
                    }
                    Err(_) if i3.is_task_cancelled() => {
                        let out_tbl = lua.create_table()?;
                        out_tbl.set("code", -1)?;
                        out_tbl.set("ok", false)?;
                        out_tbl.set("cancelled", true)?;
                        out_tbl.set("stdout", "")?;
                        out_tbl.set("stderr", "cancelled")?;
                        out_tbl.set("truncated", false)?;
                        Ok(out_tbl)
                    }
                    Err(e) => Err(mlua::Error::RuntimeError(format!("exec.run_stream: {e}"))),
                }
            },
        )?,
    )?;

    Ok(tbl)
}

fn dispatch_event(
    lua: &Lua,
    local: &Rc<RefCell<WorkerLocalState>>,
    interrupt: &Arc<InterruptState>,
    event_name: &str,
    payload: &JsonValue,
) -> Result<()> {
    // Извлекаем функции заранее, чтобы не держать borrow RefCell во время выполнения Luau
    let callbacks: Vec<Function> = {
        let st = local.borrow();
        let mut out = Vec::new();
        for listener in &st.listeners {
            if listener.event_name == event_name || listener.event_name == "*" {
                if let Ok(func) = lua.registry_value::<Function>(&listener.callback) {
                    out.push(func);
                }
            }
        }
        out
    };

    if callbacks.is_empty() {
        return Ok(());
    }

    for func in callbacks {
        let _budget = BudgetGuard::enter(interrupt, EVENT_CPU_BUDGET_MS, None);
        let arg = lua
            .to_value(payload)
            .map_err(|e| anyhow!("to_value event payload: {e}"))?;
        func.call::<()>((arg, event_name))
            .map_err(|e| anyhow!("{e}"))?;
    }
    Ok(())
}

fn dispatch_command(
    lua: &Lua,
    local: &Rc<RefCell<WorkerLocalState>>,
    interrupt: &Arc<InterruptState>,
    command_name: &str,
    arg: &str,
) -> Result<()> {
    let key_name = command_name.trim().to_ascii_lowercase();
    let func_opt = {
        let st = local.borrow();
        st.commands
            .get(&key_name)
            .and_then(|k| lua.registry_value::<Function>(k).ok())
    };
    let Some(func) = func_opt else {
        bail!("команда '{key_name}' не зарегистрирована");
    };

    let _budget = BudgetGuard::enter(interrupt, COMMAND_CPU_BUDGET_MS, None);
    func.call::<()>(arg).map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

fn handle_provider_call(
    lua: &Lua,
    local: &Rc<RefCell<WorkerLocalState>>,
    interrupt: &Arc<InterruptState>,
    last_error: &Arc<Mutex<Option<String>>>,
    plugin_id: &str,
    call: ProviderCall,
) {
    match call {
        ProviderCall::Search {
            provider_id,
            query,
            limit,
            cancel,
            reply,
        } => {
            if cancel.is_cancelled() {
                let _ = reply.send(Ok(Vec::new()));
                return;
            }
            let func_opt = {
                let st = local.borrow();
                st.providers
                    .get(&provider_id)
                    .and_then(|p| p.search.as_ref())
                    .and_then(|k| lua.registry_value::<Function>(k).ok())
            };
            let Some(func) = func_opt else {
                let _ = reply.send(Ok(Vec::new()));
                return;
            };

            let res = (|| -> Result<Vec<opvs_core::MediaItem>> {
                let _budget =
                    BudgetGuard::enter(interrupt, PROVIDER_CPU_BUDGET_MS, Some(cancel.clone()));
                let lua_res: LuaValue = func
                    .call((query, limit))
                    .map_err(|e| anyhow!("search('{provider_id}'): {e}"))?;
                let json_res: JsonValue = lua
                    .from_value(lua_res)
                    .map_err(|e| anyhow!("сериализация ответа search('{provider_id}'): {e}"))?;
                parse_media_items(plugin_id, &provider_id, json_res, limit)
            })();

            if let Err(ref err) = res {
                warn!(plugin = %plugin_id, provider = %provider_id, "Ошибка search: {err}");
                *last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err.to_string());
            }
            let _ = reply.send(res);
        }
        ProviderCall::HomeFeed {
            provider_id,
            limit,
            cancel,
            reply,
        } => {
            if cancel.is_cancelled() {
                let _ = reply.send(Ok(Vec::new()));
                return;
            }
            let func_opt = {
                let st = local.borrow();
                st.providers
                    .get(&provider_id)
                    .and_then(|p| p.home_feed.as_ref())
                    .and_then(|k| lua.registry_value::<Function>(k).ok())
            };
            let Some(func) = func_opt else {
                let _ = reply.send(Ok(Vec::new()));
                return;
            };

            let res = (|| -> Result<Vec<opvs_core::MediaItem>> {
                let _budget =
                    BudgetGuard::enter(interrupt, PROVIDER_CPU_BUDGET_MS, Some(cancel.clone()));
                let lua_res: LuaValue = func
                    .call(limit)
                    .map_err(|e| anyhow!("home_feed('{provider_id}'): {e}"))?;
                let json_res: JsonValue = lua
                    .from_value(lua_res)
                    .map_err(|e| anyhow!("сериализация ответа home_feed('{provider_id}'): {e}"))?;
                parse_media_items(plugin_id, &provider_id, json_res, limit)
            })();

            if let Err(ref err) = res {
                warn!(plugin = %plugin_id, provider = %provider_id, "Ошибка home_feed: {err}");
                *last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err.to_string());
            }
            let _ = reply.send(res);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::load_manifest_from_dir;
    use opvs_core::SearchEvent;
    use serde_json::json;

    fn make_plugin(tag: &str, toml: &str, script: &str) -> (PathBuf, LoadedManifest) {
        let dir = std::env::temp_dir().join(format!("opvs_sandbox_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plugin.toml"), toml).unwrap();
        fs::write(dir.join("init.lua"), script).unwrap();
        let loaded = load_manifest_from_dir(&dir).unwrap();
        (dir, loaded)
    }

    #[test]
    fn sandbox_blocks_io_and_readonly_mutation_and_allows_luau_syntax() {
        let (dir, loaded) = make_plugin(
            "safe",
            r#"
id = "safe-mod"
name = "Safe"
permissions = ["player_control"]
"#,
            r#"
assert(io == nil, "io must not exist in Luau sandbox")
assert(opvs.plugin.id == "safe-mod")
assert(type(opvs.plugin.downloads_dir) == "string" and #opvs.plugin.downloads_dir > 0)

-- Попытка мутировать стандартную библиотеку или opvs должна падать
local ok_str = pcall(function() string.evil = 1 end)
assert(not ok_str, "string lib must be readonly")
local ok_opvs = pcall(function() opvs.hacked = true end)
assert(not ok_opvs, "opvs table must be readonly")

-- Современный синтаксис Luau: continue + строковая интерполяция + json
local sum = 0
for i = 1, 5 do
    if i == 3 then continue end
    sum += i
end
local encoded = opvs.json.encode({ sum = sum })
local decoded = opvs.json.decode(encoded)
opvs.player.toast(`sum={decoded.sum}`)
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg, tx, None).unwrap();

        let action = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            action,
            PluginAction::Toast {
                plugin_id: "safe-mod".into(),
                message: "sum=12".into(),
            }
        );

        worker.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crypto_pkce_helpers_match_rfc7636_vector_and_ui_pill_clears_on_stop() {
        let (dir, loaded) = make_plugin(
            "pkce-pill",
            r#"
id = "pkce-mod"
name = "PKCE"
permissions = ["player_control"]
"#,
            r#"
local challenge = opvs.crypto.sha256_b64url("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")
assert(challenge == "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "RFC 7636 mismatch: " .. challenge)
local rnd = opvs.crypto.random_b64url(32)
assert(type(rnd) == "string" and #rnd >= 43)

opvs.ui.set_pill({
    label = "SH S3·1",
    icon = "check",
    active = true,
    menu = {
        { label = "Sample Series S3 — 1/13" },
        { separator = true },
        { label = "Отметить", command = "toggle_seen", checked = true },
    }
})
opvs.player.open_omnibox("sh: bind: Sample Series")
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg, tx, None).unwrap();

        let pill = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            pill,
            PluginAction::PillUpdate(PluginPillState {
                plugin_id: "pkce-mod".into(),
                label: "SH S3·1".into(),
                icon: "check".into(),
                active: true,
                menu: vec![
                    PluginPillMenuItem {
                        label: "Sample Series S3 — 1/13".into(),
                        command: "".into(),
                        arg: "".into(),
                        checked: false,
                        enabled: false,
                        separator: false,
                    },
                    PluginPillMenuItem {
                        label: "".into(),
                        command: "".into(),
                        arg: "".into(),
                        checked: false,
                        enabled: false,
                        separator: true,
                    },
                    PluginPillMenuItem {
                        label: "Отметить".into(),
                        command: "toggle_seen".into(),
                        arg: "".into(),
                        checked: true,
                        enabled: true,
                        separator: false,
                    },
                ],
            })
        );

        let omni = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            omni,
            PluginAction::OpenOmnibox {
                plugin_id: "pkce-mod".into(),
                query: "sh: bind: Sample Series".into(),
            }
        );

        worker.stop();
        let mut got_pill_clear = false;
        while let Ok(act) = rx.recv_timeout(Duration::from_millis(200)) {
            if act
                == (PluginAction::PillClear {
                    plugin_id: "pkce-mod".into(),
                })
            {
                got_pill_clear = true;
            }
        }
        assert!(got_pill_clear);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupt_aborts_infinite_loop_in_init() {
        let (dir, loaded) = make_plugin(
            "loop",
            "id = \"loop-mod\"\nname = \"Loop\"\n",
            "while true do end",
        );

        let reg = MediaProviderRegistry::new();
        let (tx, _rx) = mpsc::channel();
        let started = Instant::now();
        let res = PluginWorker::spawn(loaded, reg, tx, None);
        assert!(res.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_permissions_for_restricted_apis() {
        let (dir, loaded) = make_plugin(
            "perms",
            "id = \"no-perms\"\nname = \"No Perms\"\n",
            r#"
local ok_http = pcall(function() opvs.http.get("https://example.com") end)
assert(not ok_http)
local ok_store = pcall(function() opvs.storage.set("a", 1) end)
assert(not ok_store)
local ok_player = pcall(function() opvs.player.toast("hi") end)
assert(not ok_player)
local ok_ui = pcall(function() opvs.ui.set_pill({ label = "x" }) end)
assert(not ok_ui)
local ok_tasks = pcall(function() opvs.tasks.update({ title = "x" }) end)
assert(not ok_tasks)
local ok_events = pcall(function() opvs.events.on("seeked", function() end) end)
assert(not ok_events)
local ok_prov = pcall(function()
    opvs.providers.register({ name = "X", search = function() return {} end })
end)
assert(not ok_prov)
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, _rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg, tx, None).unwrap();
        worker.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registers_provider_serves_search_and_cleans_up_on_stop() {
        let (dir, loaded) = make_plugin(
            "prov",
            r#"
id = "shiki-demo"
name = "Shiki Demo"
permissions = ["media_provider", "storage"]
"#,
            r#"
opvs.storage.set("tag", "ANIME")
opvs.providers.register({
    name_ru = "Шикимори",
    name_en = "Shikimori",
    prefix = "sh:",
    explicit_only = true,
    priority = 60,
    search = function(query, limit)
        local badge = opvs.storage.get("tag") or "LUA"
        return {
            {
                id = "item-1",
                title = `Found: {query}`,
                subtitle = `limit={limit}`,
                url = "https://shikimori.io/animes/1",
                kind = "web_page",
                badge = badge,
                score = 5000
            }
        }
    end
})
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (action_tx, _action_rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg.clone(), action_tx, None).unwrap();
        assert_eq!(worker.registered_providers(), &["shiki-demo".to_string()]);
        let active = reg.active_providers();
        assert_eq!(active.len(), 1);
        assert!(active[0].explicit_only);

        let (search_tx, search_rx) = mpsc::channel();
        reg.start_search_bg("sh: Sample", None, 5, Duration::from_secs(3), search_tx);

        let mut got_title = String::new();
        while let Ok(ev) = search_rx.recv_timeout(Duration::from_secs(3)) {
            match ev {
                SearchEvent::ProviderResult { items, .. } => {
                    assert_eq!(items.len(), 1);
                    got_title = items[0].title.clone();
                    assert_eq!(items[0].badge, "ANIME");
                }
                SearchEvent::Completed { .. } => break,
                SearchEvent::ProviderError { error, .. } => panic!("unexpected error: {error}"),
            }
        }
        assert_eq!(got_title, "Found: Sample");

        worker.stop();
        assert!(!reg.active_providers().iter().any(|p| p.id == "shiki-demo"));
        reg.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolls_back_provider_registration_if_init_fails_later() {
        let (dir, loaded) = make_plugin(
            "rollback",
            r#"
id = "half-broken"
name = "Half Broken"
permissions = ["media_provider"]
"#,
            r#"
opvs.providers.register({
    name = "Ghost",
    search = function() return {} end
})
error("boom after register")
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, _rx) = mpsc::channel();
        assert!(PluginWorker::spawn(loaded, reg.clone(), tx, None).is_err());
        assert!(
            reg.active_providers().is_empty(),
            "провайдер упавшего плагина не должен оставаться в реестре"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatches_events_to_lua_listeners() {
        let (dir, loaded) = make_plugin(
            "events",
            r#"
id = "ev-mod"
name = "Events"
permissions = ["events", "player_control"]
"#,
            r#"
opvs.events.on("media_changed", function(ev)
    opvs.player.toast(`Playing: {ev.title}`)
end)
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg, tx, None).unwrap();

        worker.send_event(
            "media_changed".into(),
            json!({ "title": "Sample Track", "is_audio": true }),
        );

        let action = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            action,
            PluginAction::Toast {
                plugin_id: "ev-mod".into(),
                message: "Playing: Sample Track".into(),
            }
        );

        worker.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commands_emit_task_updates_and_worker_stop_clears_tasks() {
        let (dir, loaded) = make_plugin(
            "cmds",
            r#"
id = "dl-test"
name = "DL Test"
permissions = ["player_control"]
"#,
            r#"
opvs.commands.register("download", function(arg)
    opvs.tasks.update({
        id = "job-1",
        title = `Video: {arg}`,
        detail = "42% • 5.1 MiB/s",
        progress = 0.42,
        status = "running",
        can_cancel = true
    })
end)
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg, tx, None).unwrap();

        worker
            .send_command("download".into(), "1080p".into())
            .unwrap();

        let action = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            action,
            PluginAction::TaskUpdate(PluginTaskState {
                plugin_id: "dl-test".into(),
                task_id: "job-1".into(),
                title: "Video: 1080p".into(),
                detail: "42% • 5.1 MiB/s".into(),
                progress: 0.42,
                status: "running".into(),
                can_cancel: true,
                result_path: None,
            })
        );

        worker.stop();
        let mut got_task_clear = false;
        while let Ok(act) = rx.recv_timeout(Duration::from_millis(200)) {
            if act
                == (PluginAction::TaskClear {
                    plugin_id: "dl-test".into(),
                    task_id: None,
                })
            {
                got_task_clear = true;
            }
        }
        assert!(got_task_clear);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_storage_stays_consistent_between_host_and_lua_and_emits_dirty() {
        let (dir, loaded) = make_plugin(
            "shared-store",
            r#"
id = "cfg-sync"
name = "Cfg Sync"
permissions = ["storage", "player_control"]

[[settings]]
key = "api_base"
type = "text"
label = "Host"
default = "https://shikimori.io"
"#,
            r#"
opvs.commands.register("echo_host", function()
    opvs.player.toast(tostring(opvs.storage.get("api_base")))
end)
opvs.commands.register("set_host", function(arg)
    opvs.storage.set("api_base", arg)
end)
"#,
        );

        let reg = MediaProviderRegistry::new();
        let (tx, rx) = mpsc::channel();
        let mut worker = PluginWorker::spawn(loaded, reg, tx, None).unwrap();

        // Хост пишет напрямую в общий storage — Luau сразу видит новое значение
        {
            let st = worker.storage().unwrap();
            st.lock()
                .unwrap()
                .set("api_base", json!("https://shiki.one"))
                .unwrap();
        }
        worker.send_command("echo_host".into(), "".into()).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            PluginAction::Toast {
                plugin_id: "cfg-sync".into(),
                message: "https://shiki.one".into(),
            }
        );

        // Luau меняет настройку — хост получает SettingsDirty и сразу видит новое значение
        worker
            .send_command("set_host".into(), "https://mirror.example".into())
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            PluginAction::SettingsDirty {
                plugin_id: "cfg-sync".into(),
            }
        );
        {
            let st = worker.storage().unwrap();
            assert_eq!(
                st.lock().unwrap().get("api_base"),
                Some(&json!("https://mirror.example"))
            );
        }

        worker.stop();
        let _ = fs::remove_dir_all(&dir);
    }
}
