use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use anyhow::{bail, Context, Result};
use opvs_core::{OpvsEvent, SearchCancel};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::manifest::{LoadedManifest, PluginPermission, PluginSettingKind, PluginSettingSpec};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr;

    type Handle = *mut c_void;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    pub struct ChildJobGuard {
        handle: Handle,
    }

    impl ChildJobGuard {
        pub fn attach(child: &Child) -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(ptr::null_mut(), ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info = JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    let _ = CloseHandle(job);
                    return None;
                }
                if AssignProcessToJobObject(job, child.as_raw_handle()) == 0 {
                    let _ = CloseHandle(job);
                    return None;
                }
                Some(Self { handle: job })
            }
        }

        pub fn terminate_tree(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = TerminateJobObject(self.handle, 1);
                    let _ = CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }

    impl Drop for ChildJobGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }
}

#[cfg(not(windows))]
mod win_job {
    use std::process::Child;

    pub struct ChildJobGuard;

    impl ChildJobGuard {
        pub fn attach(_child: &Child) -> Option<Self> {
            None
        }

        pub fn terminate_tree(&mut self) {}
    }
}

fn kill_child_tree(child: &mut std::process::Child, job: &mut Option<win_job::ChildJobGuard>) {
    if let Some(ref mut guard) = job {
        guard.terminate_tree();
    }
    let _ = child.kill();
    let _ = child.wait();
}

const DEFAULT_HTTP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DEFAULT_ACCEPT_LANGUAGE: &str = "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7";

const MAX_URL_LEN: usize = 4096;
const MAX_HTTP_HEADERS: usize = 32;
const MAX_HTTP_REQ_BODY_BYTES: usize = 1024 * 1024;
const MAX_HTTP_RESP_BODY_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_HTTP_TIMEOUT_MS: u64 = 10_000;
const MAX_HTTP_TIMEOUT_MS: u64 = 30_000;

const MAX_EXEC_ARGS: usize = 64;
const MAX_EXEC_ARG_LEN: usize = 4096;
const MAX_EXEC_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STREAM_LINE_BYTES: usize = 4096;
const DEFAULT_EXEC_TIMEOUT_MS: u64 = 15_000;
const MAX_EXEC_TIMEOUT_MS: u64 = 900_000; // 15 минут для длинных загрузок

/// Состояние жизненного цикла отдельного внешнего плагина.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginStatus {
    Disabled,
    Running,
    Error,
}

impl PluginStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Running => "running",
            Self::Error => "error",
        }
    }
}

/// Текущее значение одного поля настроек плагина для отрисовки в Настройках OPVS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSettingState {
    pub spec: PluginSettingSpec,
    pub text_value: String,
    pub bool_value: bool,
    pub is_set: bool,
}

/// Вычисляет отображаемое состояние настройки из схемы `plugin.toml` и значения в `storage.json`.
pub fn resolve_setting_state(
    spec: &PluginSettingSpec,
    stored: Option<&Value>,
) -> PluginSettingState {
    match spec.kind {
        PluginSettingKind::Action => PluginSettingState {
            spec: spec.clone(),
            text_value: String::new(),
            bool_value: false,
            is_set: false,
        },
        PluginSettingKind::Toggle => {
            let (val, is_set) = match stored {
                Some(Value::Bool(b)) => (*b, true),
                _ => (spec.default_bool(), false),
            };
            PluginSettingState {
                spec: spec.clone(),
                text_value: if val { "true" } else { "false" }.to_string(),
                bool_value: val,
                is_set,
            }
        }
        PluginSettingKind::Text
        | PluginSettingKind::Secret
        | PluginSettingKind::Select
        | PluginSettingKind::Path => {
            let extracted = match stored {
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };
            let is_set = extracted.is_some();
            let text_value = extracted.unwrap_or_else(|| spec.default_string());
            PluginSettingState {
                spec: spec.clone(),
                text_value,
                bool_value: false,
                is_set,
            }
        }
    }
}

/// Срез состояния плагина для отображения в Настройках OPVS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSnapshot {
    pub id: String,
    pub name: String,
    pub name_en: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub description_en: String,
    pub dir: PathBuf,
    pub enabled: bool,
    pub status: PluginStatus,
    pub permissions: Vec<PluginPermission>,
    pub registered_providers: Vec<String>,
    pub settings: Vec<PluginSettingSpec>,
    pub last_error: Option<String>,
}

impl PluginSnapshot {
    pub fn display_name(&self, is_en: bool) -> &str {
        if is_en && !self.name_en.is_empty() {
            &self.name_en
        } else {
            &self.name
        }
    }

    pub fn display_description(&self, is_en: bool) -> &str {
        if is_en && !self.description_en.is_empty() {
            &self.description_en
        } else {
            &self.description
        }
    }

    pub fn has_settings(&self) -> bool {
        !self.settings.is_empty()
    }
}

/// Состояние фоновой задачи плагина для универсальной полоски прогресса под `TopBar`.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginTaskState {
    pub plugin_id: String,
    pub task_id: String,
    pub title: String,
    pub detail: String,
    /// `0.0..=1.0` для точного прогресса, `< 0.0` для неопределённого (индикатор активности).
    pub progress: f32,
    /// `"running"`, `"done"`, `"error"`, `"cancelled"`.
    pub status: String,
    pub can_cancel: bool,
    pub result_path: Option<String>,
}

/// Пункт нативного выпадающего меню, привязанного к пилюле плагина в `PlayerBar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPillMenuItem {
    pub label: String,
    pub command: String,
    pub arg: String,
    pub checked: bool,
    pub enabled: bool,
    pub separator: bool,
}

/// Компактная динамическая пилюля плагина в `PlayerBar` (исчезает, когда плагин её снимает).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPillState {
    pub plugin_id: String,
    pub label: String,
    pub icon: String,
    pub active: bool,
    pub menu: Vec<PluginPillMenuItem>,
}

/// Список просмотренных видео-путей от активного плагина-трекера (для глазиков в плейлисте).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginWatchedState {
    pub plugin_id: String,
    pub toggle_command: String,
    pub watched_uris: Vec<String>,
}

/// Команда, которую плагин может безопасно отправить в хост.
#[derive(Debug, Clone, PartialEq)]
pub enum PluginAction {
    PlayNative {
        plugin_id: String,
        uri: String,
    },
    OpenWeb {
        plugin_id: String,
        url: String,
    },
    OpenOmnibox {
        plugin_id: String,
        query: String,
    },
    TogglePlayPause {
        plugin_id: String,
    },
    Toast {
        plugin_id: String,
        message: String,
    },
    OpenPath {
        plugin_id: String,
        path: String,
    },
    TaskUpdate(PluginTaskState),
    TaskClear {
        plugin_id: String,
        task_id: Option<String>,
    },
    PillUpdate(PluginPillState),
    PillClear {
        plugin_id: String,
    },
    WatchedUpdate(PluginWatchedState),
    WatchedClear {
        plugin_id: String,
    },
    /// Сигнал UI перечитать значения настроек плагина (если сам скрипт изменил `storage`).
    SettingsDirty {
        plugin_id: String,
    },
}

/// Преобразует внутреннее событие `EventBus` в пару `(event_name, payload)` для Luau.
pub fn map_opvs_event(event: &OpvsEvent) -> Option<(&'static str, Value)> {
    match event {
        OpvsEvent::PlaybackStateChanged { playing } => {
            Some(("playback_state", json!({ "playing": playing })))
        }
        OpvsEvent::MediaChanged {
            title,
            uri,
            duration,
            is_audio,
        } => Some((
            "media_changed",
            json!({
                "title": title,
                "uri": uri,
                "duration": duration,
                "is_audio": is_audio,
            }),
        )),
        OpvsEvent::PlaybackProgress {
            title,
            uri,
            position,
            duration,
            is_audio,
        } => Some((
            "playback_progress",
            json!({
                "title": title,
                "uri": uri,
                "position": position,
                "duration": duration,
                "is_audio": is_audio,
            }),
        )),
        OpvsEvent::Seeked { position } => Some(("seeked", json!({ "position": position }))),
        OpvsEvent::RoomStateChanged {
            in_room,
            room_id,
            peer_count,
        } => Some((
            "room_state",
            json!({
                "in_room": in_room,
                "room_id": room_id,
                "peer_count": peer_count,
            }),
        )),
        OpvsEvent::StatusMessage(msg) => Some(("status_message", json!({ "message": msg }))),
        OpvsEvent::PlayPauseRequested
        | OpvsEvent::OpenFileRequested { .. }
        | OpvsEvent::OpenWebRequested { .. }
        | OpvsEvent::ModuleToggled { .. } => None,
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequestSpec {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HttpResponseData {
    pub status: u16,
    pub ok: bool,
    pub final_url: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub truncated: bool,
}

pub fn validate_http_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_LEN {
        bail!("URL пустой или превышает лимит {MAX_URL_LEN} байт");
    }
    if trimmed.chars().any(|c| c.is_control()) {
        bail!("URL содержит управляющие символы");
    }
    let low = trimmed.to_ascii_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        bail!("допускаются только схемы http:// и https://");
    }
    Ok(trimmed.to_string())
}

/// Безопасный синхронный HTTP-клиент для рабочего потока плагина
/// (HTTP/2 ALPN, cookie store в памяти сессии, gzip/deflate/brotli).
pub struct HttpBridge {
    client: reqwest::blocking::Client,
}

impl HttpBridge {
    pub fn new() -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .cookie_store(true)
            .gzip(true)
            .deflate(true)
            .brotli(true)
            .http2_adaptive_window(true)
            .redirect(reqwest::redirect::Policy::limited(5))
            .connect_timeout(Duration::from_secs(8))
            .build()
            .context("не удалось создать HTTP-клиент для плагина")?;
        Ok(Self { client })
    }

    pub fn request(&self, spec: HttpRequestSpec) -> Result<HttpResponseData> {
        let url = validate_http_url(&spec.url)?;
        let method_upper = spec.method.trim().to_ascii_uppercase();
        let method = match method_upper.as_str() {
            "GET" => reqwest::Method::GET,
            "POST" => reqwest::Method::POST,
            "PUT" => reqwest::Method::PUT,
            "PATCH" => reqwest::Method::PATCH,
            "DELETE" => reqwest::Method::DELETE,
            "HEAD" => reqwest::Method::HEAD,
            other => bail!("неподдерживаемый HTTP-метод: {other}"),
        };

        if spec.headers.len() > MAX_HTTP_HEADERS {
            bail!("слишком много HTTP-заголовков (лимит {MAX_HTTP_HEADERS})");
        }
        if let Some(body) = &spec.body {
            if body.len() > MAX_HTTP_REQ_BODY_BYTES {
                bail!("тело запроса превышает лимит {MAX_HTTP_REQ_BODY_BYTES} байт");
            }
        }

        let timeout_ms = if spec.timeout_ms == 0 {
            DEFAULT_HTTP_TIMEOUT_MS
        } else {
            spec.timeout_ms.clamp(250, MAX_HTTP_TIMEOUT_MS)
        };

        let mut req = self
            .client
            .request(method, &url)
            .timeout(Duration::from_millis(timeout_ms));

        let mut has_ua = false;
        let mut has_accept_lang = false;

        for (k, v) in &spec.headers {
            let name = k.trim();
            if name.is_empty() || name.len() > 128 || v.len() > 4096 {
                bail!("некорректный HTTP-заголовок '{name}'");
            }
            if name.eq_ignore_ascii_case("user-agent") {
                has_ua = true;
            } else if name.eq_ignore_ascii_case("accept-language") {
                has_accept_lang = true;
            }
            req = req.header(name, v.as_str());
        }

        if !has_ua {
            req = req.header("User-Agent", DEFAULT_HTTP_USER_AGENT);
        }
        if !has_accept_lang {
            req = req.header("Accept-Language", DEFAULT_ACCEPT_LANGUAGE);
        }

        if let Some(body) = spec.body {
            req = req.body(body);
        }

        let mut resp = req.send().context("ошибка HTTP-запроса плагина")?;
        let status = resp.status().as_u16();
        let ok = resp.status().is_success();
        let final_url = resp.url().to_string();

        let mut headers = BTreeMap::new();
        for (k, v) in resp.headers() {
            if headers.len() >= 64 {
                break;
            }
            if let Ok(val_str) = v.to_str() {
                headers.insert(k.as_str().to_ascii_lowercase(), val_str.to_string());
            }
        }

        let (bytes, truncated) = read_capped(&mut resp, MAX_HTTP_RESP_BODY_BYTES)
            .context("ошибка чтения HTTP-ответа плагина")?;
        let body = String::from_utf8_lossy(&bytes).into_owned();

        Ok(HttpResponseData {
            status,
            ok,
            final_url,
            headers,
            body,
            truncated,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecOutput {
    pub code: i32,
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Безопасный запуск разрешённых локальных утилит (без shell, с таймаутом и лимитом вывода).
#[derive(Debug, Clone)]
pub struct ExecBridge {
    allowed_roots: Vec<PathBuf>,
}

impl ExecBridge {
    pub fn new(plugin_dir: &Path, shared_assets_dir: Option<&Path>) -> Self {
        let mut allowed_roots = Vec::new();
        if let Ok(dir) = fs::canonicalize(plugin_dir) {
            let bin_sub = dir.join("bin");
            if let Ok(canon_bin) = fs::canonicalize(&bin_sub) {
                allowed_roots.push(canon_bin);
            }
            allowed_roots.push(dir);
        }
        if let Some(assets) = shared_assets_dir {
            if let Ok(canon_assets) = fs::canonicalize(assets) {
                allowed_roots.push(canon_assets);
            }
        }
        Self { allowed_roots }
    }

    pub fn resolve_binary(&self, manifest: &LoadedManifest, bin_name: &str) -> Result<PathBuf> {
        if !manifest.has_permission(PluginPermission::ExecLocal) {
            bail!("у плагина нет права 'exec_local'");
        }
        let clean_name = bin_name.trim();
        if !manifest.is_bin_allowed(clean_name) {
            bail!("бинарник '{clean_name}' не указан в allowed_bins манифеста");
        }
        if clean_name.contains('/') || clean_name.contains('\\') || clean_name.contains("..") {
            bail!("пути в имени бинарника запрещены: '{clean_name}'");
        }

        for root in &self.allowed_roots {
            let candidate = root.join(clean_name);
            if let Ok(canon) = fs::canonicalize(&candidate) {
                if canon.is_file() && canon.starts_with(root) {
                    return Ok(canon);
                }
            }
        }

        bail!("разрешённый бинарник '{clean_name}' не найден в каталогах плагина/assets");
    }

    /// Проверяет, доступен ли разрешённый бинарник (например, опциональный `ffmpeg.exe` в `bin/`).
    pub fn has_binary(&self, manifest: &LoadedManifest, bin_name: &str) -> bool {
        self.resolve_binary(manifest, bin_name).is_ok()
    }

    pub fn run(
        &self,
        manifest: &LoadedManifest,
        bin_name: &str,
        args: &[String],
        timeout_ms: u64,
        cancel: Option<&SearchCancel>,
        stop_flags: &[&AtomicBool],
    ) -> Result<ExecOutput> {
        let bin_path = self.resolve_binary(manifest, bin_name)?;
        validate_exec_args(args)?;

        if cancel.map(|c| c.is_cancelled()).unwrap_or(false)
            || stop_flags.iter().any(|f| f.load(Ordering::Acquire))
        {
            bail!("запуск '{bin_name}' отменён");
        }

        let effective_timeout = effective_exec_timeout(timeout_ms);
        let mut child = spawn_no_window(&bin_path, args, &manifest.dir)?;
        let mut job = win_job::ChildJobGuard::attach(&child);

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let out_handle = thread::spawn(move || match stdout_pipe {
            Some(mut pipe) => read_capped(&mut pipe, MAX_EXEC_OUTPUT_BYTES).unwrap_or_default(),
            None => (Vec::new(), false),
        });
        let err_handle = thread::spawn(move || match stderr_pipe {
            Some(mut pipe) => read_capped(&mut pipe, MAX_EXEC_OUTPUT_BYTES).unwrap_or_default(),
            None => (Vec::new(), false),
        });

        let started = Instant::now();
        let exit_status = loop {
            if cancel.map(|c| c.is_cancelled()).unwrap_or(false)
                || stop_flags.iter().any(|f| f.load(Ordering::Acquire))
            {
                kill_child_tree(&mut child, &mut job);
                let _ = out_handle.join();
                let _ = err_handle.join();
                bail!("запуск '{bin_name}' отменён");
            }

            if let Some(status) = child.try_wait().context("ошибка ожидания процесса")?
            {
                break status;
            }

            if started.elapsed() >= effective_timeout {
                kill_child_tree(&mut child, &mut job);
                let _ = out_handle.join();
                let _ = err_handle.join();
                bail!(
                    "таймаут запуска '{bin_name}' ({} мс)",
                    effective_timeout.as_millis()
                );
            }

            thread::sleep(Duration::from_millis(15));
        };

        let (out_bytes, out_trunc) = out_handle.join().unwrap_or_default();
        let (err_bytes, err_trunc) = err_handle.join().unwrap_or_default();

        let code = exit_status.code().unwrap_or(-1);
        Ok(ExecOutput {
            code,
            ok: exit_status.success(),
            stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
            truncated: out_trunc || err_trunc,
        })
    }

    /// Потоковый запуск бинарника: отдаёт каждую строку stdout в `on_line` в реальном времени
    /// и поддерживает мгновенную отмену через `cancel_flag`.
    pub fn run_streaming<F>(
        &self,
        manifest: &LoadedManifest,
        bin_name: &str,
        args: &[String],
        timeout_ms: u64,
        stop_flags: &[&AtomicBool],
        mut on_line: F,
    ) -> Result<ExecOutput>
    where
        F: FnMut(String),
    {
        let bin_path = self.resolve_binary(manifest, bin_name)?;
        validate_exec_args(args)?;

        if stop_flags.iter().any(|f| f.load(Ordering::Acquire)) {
            bail!("запуск '{bin_name}' отменён");
        }

        let effective_timeout = effective_exec_timeout(timeout_ms);
        let mut child = spawn_no_window(&bin_path, args, &manifest.dir)?;
        let mut job = win_job::ChildJobGuard::attach(&child);

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let (line_tx, line_rx) = mpsc::channel::<String>();

        let out_handle = thread::spawn(move || match stdout_pipe {
            Some(mut pipe) => read_streaming_lines(&mut pipe, MAX_EXEC_OUTPUT_BYTES, line_tx),
            None => (Vec::new(), false),
        });
        let err_handle = thread::spawn(move || match stderr_pipe {
            Some(mut pipe) => read_capped(&mut pipe, MAX_EXEC_OUTPUT_BYTES).unwrap_or_default(),
            None => (Vec::new(), false),
        });

        let started = Instant::now();
        let exit_status = loop {
            while let Ok(line) = line_rx.try_recv() {
                on_line(line);
            }

            if stop_flags.iter().any(|f| f.load(Ordering::Acquire)) {
                kill_child_tree(&mut child, &mut job);
                let _ = out_handle.join();
                let _ = err_handle.join();
                bail!("запуск '{bin_name}' отменён");
            }

            if let Some(status) = child.try_wait().context("ошибка ожидания процесса")?
            {
                break status;
            }

            if started.elapsed() >= effective_timeout {
                kill_child_tree(&mut child, &mut job);
                let _ = out_handle.join();
                let _ = err_handle.join();
                bail!(
                    "таймаут запуска '{bin_name}' ({} мс)",
                    effective_timeout.as_millis()
                );
            }

            thread::sleep(Duration::from_millis(15));
        };

        let (out_bytes, out_trunc) = out_handle.join().unwrap_or_default();
        let (err_bytes, err_trunc) = err_handle.join().unwrap_or_default();
        while let Ok(line) = line_rx.try_recv() {
            on_line(line);
        }

        let code = exit_status.code().unwrap_or(-1);
        Ok(ExecOutput {
            code,
            ok: exit_status.success(),
            stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
            truncated: out_trunc || err_trunc,
        })
    }
}

fn validate_exec_args(args: &[String]) -> Result<()> {
    if args.len() > MAX_EXEC_ARGS {
        bail!("слишком много аргументов запуска (лимит {MAX_EXEC_ARGS})");
    }
    for arg in args {
        if arg.len() > MAX_EXEC_ARG_LEN || arg.contains('\0') {
            bail!("недопустимый аргумент запуска");
        }
    }
    Ok(())
}

fn effective_exec_timeout(timeout_ms: u64) -> Duration {
    if timeout_ms == 0 {
        Duration::from_millis(DEFAULT_EXEC_TIMEOUT_MS)
    } else {
        Duration::from_millis(timeout_ms.clamp(200, MAX_EXEC_TIMEOUT_MS))
    }
}

fn spawn_no_window(bin_path: &Path, args: &[String], cwd: &Path) -> Result<std::process::Child> {
    let mut cmd = Command::new(bin_path);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn()
        .with_context(|| format!("не удалось запустить {}", bin_path.display()))
}

fn read_streaming_lines<R: Read>(
    reader: &mut R,
    max_total_bytes: usize,
    line_tx: mpsc::Sender<String>,
) -> (Vec<u8>, bool) {
    let mut all = Vec::new();
    let mut truncated = false;
    let mut line_buf = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &chunk[..n] {
                    if all.len() < max_total_bytes {
                        all.push(b);
                    } else {
                        truncated = true;
                    }

                    if b == b'\n' || b == b'\r' {
                        if !line_buf.is_empty() {
                            let s = String::from_utf8_lossy(&line_buf).into_owned();
                            let _ = line_tx.send(s);
                            line_buf.clear();
                        }
                    } else if line_buf.len() < MAX_STREAM_LINE_BYTES {
                        line_buf.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }

    if !line_buf.is_empty() {
        let s = String::from_utf8_lossy(&line_buf).into_owned();
        let _ = line_tx.send(s);
    }

    (all, truncated)
}

fn read_capped<R: Read>(reader: &mut R, max_bytes: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf)?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{load_manifest_from_dir, parse_and_validate_toml};

    #[test]
    fn resolves_setting_states_with_defaults_and_overrides() {
        let m = parse_and_validate_toml(
            r#"
id = "cfg-demo"
name = "Cfg"
permissions = ["storage"]

[[settings]]
key = "enabled_flag"
type = "toggle"
label = "Flag"
default = true

[[settings]]
key = "mirror"
type = "text"
label = "Mirror"
default = "https://shikimori.io"

[[settings]]
key = "token"
type = "secret"
label = "Token"
"#,
        )
        .unwrap();

        let s0 = resolve_setting_state(&m.settings[0], None);
        assert!(s0.bool_value);
        assert!(!s0.is_set);

        let s0_off = resolve_setting_state(&m.settings[0], Some(&json!(false)));
        assert!(!s0_off.bool_value);
        assert!(s0_off.is_set);

        let s1 = resolve_setting_state(&m.settings[1], None);
        assert_eq!(s1.text_value, "https://shikimori.io");
        assert!(!s1.is_set);

        let s1_custom = resolve_setting_state(&m.settings[1], Some(&json!("https://shiki.one")));
        assert_eq!(s1_custom.text_value, "https://shiki.one");
        assert!(s1_custom.is_set);

        let s2 = resolve_setting_state(&m.settings[2], Some(&json!("secret-123")));
        assert!(s2.is_set);
        assert_eq!(s2.text_value, "secret-123");
    }

    #[test]
    fn maps_relevant_opvs_events_to_json() {
        let (name, val) = map_opvs_event(&OpvsEvent::MediaChanged {
            title: "Sample Track".into(),
            uri: "C:/media/sample.flac".into(),
            duration: 506.0,
            is_audio: true,
        })
        .unwrap();
        assert_eq!(name, "media_changed");
        assert_eq!(val["title"], json!("Sample Track"));
        assert_eq!(val["is_audio"], json!(true));

        let (name2, val2) = map_opvs_event(&OpvsEvent::RoomStateChanged {
            in_room: true,
            room_id: "OPVS-42".into(),
            peer_count: 3,
        })
        .unwrap();
        assert_eq!(name2, "room_state");
        assert_eq!(val2["peer_count"], json!(3));

        let (name3, val3) = map_opvs_event(&OpvsEvent::PlaybackProgress {
            title: "Ep 05".into(),
            uri: "F:/anime/ep05.mkv".into(),
            position: 1180.0,
            duration: 1440.0,
            is_audio: false,
        })
        .unwrap();
        assert_eq!(name3, "playback_progress");
        assert_eq!(val3["position"], json!(1180.0));
        assert_eq!(val3["duration"], json!(1440.0));

        assert!(map_opvs_event(&OpvsEvent::PlayPauseRequested).is_none());
    }

    #[test]
    fn http_url_validation_allows_http_and_blocks_unsafe_schemes() {
        assert!(validate_http_url("https://example.com/api?q=1").is_ok());
        assert!(validate_http_url("http://127.0.0.1:8080/ping").is_ok());
        assert!(validate_http_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());
        assert!(validate_http_url("https://example.com/\r\nX-Inject: 1").is_err());
        assert!(validate_http_url(&format!("https://a.ru/{}", "x".repeat(MAX_URL_LEN))).is_err());
    }

    #[test]
    fn read_capped_truncates_safely() {
        let payload = b"0123456789abcdef";
        let mut cursor = std::io::Cursor::new(payload);
        let (bytes, trunc) = read_capped(&mut cursor, 10).unwrap();
        assert_eq!(bytes, b"0123456789");
        assert!(trunc);

        let mut cursor2 = std::io::Cursor::new(payload);
        let (bytes2, trunc2) = read_capped(&mut cursor2, 16).unwrap();
        assert_eq!(bytes2, payload);
        assert!(!trunc2);
    }

    #[test]
    fn read_streaming_lines_splits_cr_and_lf() {
        let payload = b"line1\rline2\nline3\r\nlast";
        let mut cursor = std::io::Cursor::new(payload);
        let (tx, rx) = mpsc::channel();
        let (all, trunc) = read_streaming_lines(&mut cursor, 1024, tx);
        assert!(!trunc);
        assert_eq!(all, payload);
        let lines: Vec<String> = rx.try_iter().collect();
        assert_eq!(lines, vec!["line1", "line2", "line3", "last"]);
    }

    #[test]
    fn exec_bridge_enforces_whitelist_and_resolves_from_assets_and_bin() {
        let base = std::env::temp_dir().join(format!("opvs_exec_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let plugin_dir = base.join("plugins").join("dl-mod");
        let bin_dir = plugin_dir.join("bin");
        let assets_dir = base.join("assets");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&assets_dir).unwrap();

        fs::write(
            plugin_dir.join("plugin.toml"),
            r#"
id = "dl-mod"
name = "DL Mod"
permissions = ["exec_local"]
allowed_bins = ["yt-dlp.exe", "ffmpeg.exe"]
"#,
        )
        .unwrap();
        fs::write(plugin_dir.join("init.lua"), "return {}").unwrap();
        fs::write(assets_dir.join("yt-dlp.exe"), b"stub").unwrap();
        fs::write(bin_dir.join("ffmpeg.exe"), b"stub").unwrap();
        fs::write(assets_dir.join("other.exe"), b"stub").unwrap();

        let loaded = load_manifest_from_dir(&plugin_dir).unwrap();
        let bridge = ExecBridge::new(&loaded.dir, Some(&assets_dir));

        let resolved = bridge.resolve_binary(&loaded, "yt-dlp.exe").unwrap();
        assert!(resolved.ends_with("yt-dlp.exe"));
        assert!(bridge.has_binary(&loaded, "ffmpeg.exe"));
        assert!(!bridge.has_binary(&loaded, "other.exe"));
        assert!(bridge.resolve_binary(&loaded, "other.exe").is_err());
        assert!(bridge.resolve_binary(&loaded, "../yt-dlp.exe").is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
