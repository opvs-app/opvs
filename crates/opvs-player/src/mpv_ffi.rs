use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use libloading::Library;
use tracing::{error, warn};

#[repr(C)]
pub struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
pub struct MpvRenderContext {
    _private: [u8; 0],
}

#[repr(C)]
pub struct MpvRenderParam {
    pub param_type: c_int,
    pub data: *mut c_void,
}

#[repr(C)]
#[allow(dead_code)]
pub struct MpvEvent {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
struct MpvEventLogMessage {
    prefix: *const c_char,
    level: *const c_char,
    text: *const c_char,
    log_level: c_int,
}

#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
}

pub const MPV_FORMAT_FLAG: c_int = 3;
pub const MPV_FORMAT_INT64: c_int = 4;
pub const MPV_FORMAT_DOUBLE: c_int = 5;

pub const MPV_EVENT_NONE: c_int = 0;
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
const MPV_EVENT_LOG_MESSAGE: c_int = 2;
const MPV_EVENT_START_FILE: c_int = 6;
pub const MPV_EVENT_END_FILE: c_int = 7;
pub const MPV_EVENT_FILE_LOADED: c_int = 8;
pub const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;

const MPV_LOG_LEVEL_ERROR: c_int = 20;
const MPV_END_FILE_REASON_ERROR: c_int = 4;

pub const MPV_RENDER_UPDATE_FRAME: u64 = 1;

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const MPV_RENDER_PARAM_SW_SIZE: c_int = 17;
const MPV_RENDER_PARAM_SW_FORMAT: c_int = 18;
const MPV_RENDER_PARAM_SW_STRIDE: c_int = 19;
const MPV_RENDER_PARAM_SW_POINTER: c_int = 20;

type UpdateCbFn = unsafe extern "C" fn(*mut c_void);

#[allow(dead_code)]
pub struct MpvLib {
    _lib: Library,
    pub client_api_version: unsafe extern "C" fn() -> c_ulong,
    pub create: unsafe extern "C" fn() -> *mut MpvHandle,
    pub initialize: unsafe extern "C" fn(*mut MpvHandle) -> c_int,
    pub terminate_destroy: unsafe extern "C" fn(*mut MpvHandle),
    pub set_option_string:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int,
    pub set_property_string:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int,
    pub set_property:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    pub get_property:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    pub get_property_string: unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> *mut c_char,
    pub free: unsafe extern "C" fn(*mut c_void),
    pub command: unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int,
    pub command_async: unsafe extern "C" fn(*mut MpvHandle, u64, *const *const c_char) -> c_int,
    pub request_log_messages: unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> c_int,
    pub wait_event: unsafe extern "C" fn(*mut MpvHandle, f64) -> *mut MpvEvent,
    pub error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    pub render_context_create: unsafe extern "C" fn(
        *mut *mut MpvRenderContext,
        *mut MpvHandle,
        *mut MpvRenderParam,
    ) -> c_int,
    pub render_context_set_update_callback:
        unsafe extern "C" fn(*mut MpvRenderContext, Option<UpdateCbFn>, *mut c_void),
    pub render_context_update: unsafe extern "C" fn(*mut MpvRenderContext) -> u64,
    pub render_context_render:
        unsafe extern "C" fn(*mut MpvRenderContext, *mut MpvRenderParam) -> c_int,
    pub render_context_free: unsafe extern "C" fn(*mut MpvRenderContext),
}

impl MpvLib {
    pub fn load(path: &Path) -> Result<Self> {
        unsafe {
            let lib = Library::new(path)
                .with_context(|| format!("Не удалось загрузить DLL: {}", path.display()))?;

            let client_api_version =
                *lib.get::<unsafe extern "C" fn() -> c_ulong>(b"mpv_client_api_version\0")?;
            let create = *lib.get::<unsafe extern "C" fn() -> *mut MpvHandle>(b"mpv_create\0")?;
            let initialize =
                *lib.get::<unsafe extern "C" fn(*mut MpvHandle) -> c_int>(b"mpv_initialize\0")?;
            let terminate_destroy =
                *lib.get::<unsafe extern "C" fn(*mut MpvHandle)>(b"mpv_terminate_destroy\0")?;
            let set_option_string = *lib.get::<unsafe extern "C" fn(
                *mut MpvHandle,
                *const c_char,
                *const c_char,
            ) -> c_int>(b"mpv_set_option_string\0")?;
            let set_property_string = *lib.get::<unsafe extern "C" fn(
                *mut MpvHandle,
                *const c_char,
                *const c_char,
            ) -> c_int>(b"mpv_set_property_string\0")?;
            let set_property = *lib.get::<unsafe extern "C" fn(
                *mut MpvHandle,
                *const c_char,
                c_int,
                *mut c_void,
            ) -> c_int>(b"mpv_set_property\0")?;
            let get_property = *lib.get::<unsafe extern "C" fn(
                *mut MpvHandle,
                *const c_char,
                c_int,
                *mut c_void,
            ) -> c_int>(b"mpv_get_property\0")?;
            let get_property_string =
                *lib.get::<unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> *mut c_char>(
                    b"mpv_get_property_string\0",
                )?;
            let free = *lib.get::<unsafe extern "C" fn(*mut c_void)>(b"mpv_free\0")?;
            let command = *lib
                .get::<unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int>(
                    b"mpv_command\0",
                )?;
            let command_async = *lib.get::<unsafe extern "C" fn(
                *mut MpvHandle,
                u64,
                *const *const c_char,
            ) -> c_int>(b"mpv_command_async\0")?;
            let request_log_messages = *lib
                .get::<unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> c_int>(
                    b"mpv_request_log_messages\0",
                )?;
            let wait_event = *lib
                .get::<unsafe extern "C" fn(*mut MpvHandle, f64) -> *mut MpvEvent>(
                    b"mpv_wait_event\0",
                )?;
            let error_string =
                *lib.get::<unsafe extern "C" fn(c_int) -> *const c_char>(b"mpv_error_string\0")?;
            let render_context_create =
                *lib.get::<unsafe extern "C" fn(
                    *mut *mut MpvRenderContext,
                    *mut MpvHandle,
                    *mut MpvRenderParam,
                ) -> c_int>(b"mpv_render_context_create\0")?;
            let render_context_set_update_callback = *lib.get::<unsafe extern "C" fn(
                *mut MpvRenderContext,
                Option<UpdateCbFn>,
                *mut c_void,
            )>(
                b"mpv_render_context_set_update_callback\0",
            )?;
            let render_context_update = *lib
                .get::<unsafe extern "C" fn(*mut MpvRenderContext) -> u64>(
                    b"mpv_render_context_update\0",
                )?;
            let render_context_render = *lib.get::<unsafe extern "C" fn(
                *mut MpvRenderContext,
                *mut MpvRenderParam,
            ) -> c_int>(
                b"mpv_render_context_render\0"
            )?;
            let render_context_free = *lib
                .get::<unsafe extern "C" fn(*mut MpvRenderContext)>(b"mpv_render_context_free\0")?;

            Ok(Self {
                _lib: lib,
                client_api_version,
                create,
                initialize,
                terminate_destroy,
                set_option_string,
                set_property_string,
                set_property,
                get_property,
                get_property_string,
                free,
                command,
                command_async,
                request_log_messages,
                wait_event,
                error_string,
                render_context_create,
                render_context_set_update_callback,
                render_context_update,
                render_context_render,
                render_context_free,
            })
        }
    }

    /// Загружает `libmpv-2.dll` один раз на процесс и держит её в кэше,
    /// чтобы безопасно выгружать и пересоздавать `MpvInstance` без `FreeLibrary`.
    pub fn load_cached(path: &Path) -> Result<Arc<Self>> {
        static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<MpvLib>>>> = OnceLock::new();
        let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(existing) = map.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Ok(Arc::clone(existing));
        }
        let loaded = Arc::new(Self::load(path)?);
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        Ok(Arc::clone(guard.entry(key).or_insert(loaded)))
    }

    pub fn err_text(&self, code: c_int) -> String {
        unsafe {
            let ptr = (self.error_string)(code);
            if ptr.is_null() {
                format!("mpv error {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }
}

type BoxedUpdateCb = Box<dyn Fn() + Send + Sync>;

unsafe extern "C" fn mpv_update_trampoline(ctx: *mut c_void) {
    if !ctx.is_null() {
        let cb = &*(ctx as *const BoxedUpdateCb);
        cb();
    }
}

pub struct MpvInstance {
    handle: *mut MpvHandle,
    render_ctx: *mut MpvRenderContext,
    update_cb: *mut BoxedUpdateCb,
    api: Arc<MpvLib>,
    file_loaded: Cell<bool>,
    load_epoch: Cell<u64>,
}

unsafe impl Send for MpvInstance {}

impl MpvInstance {
    /// Создаёт основной инстанс `libmpv`.
    /// Если передан `video_wid` (дочерний `WS_DISABLED` HWND), включается нативный
    /// zero-copy D3D11-вывод (`vo=gpu-next` + `gpu-api=d3d11` + `d3d11-flip=yes`).
    pub fn new(dll_path: &Path, video_wid: Option<isize>) -> Result<Self> {
        let api = MpvLib::load_cached(dll_path)?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            bail!("mpv_create вернул NULL");
        }
        let inst = Self {
            handle,
            render_ctx: std::ptr::null_mut(),
            update_cb: std::ptr::null_mut(),
            api,
            file_loaded: Cell::new(false),
            load_epoch: Cell::new(0),
        };

        if let Some(wid) = video_wid.filter(|w| *w != 0) {
            let wid_str = wid.to_string();
            inst.set_option_string("wid", &wid_str)?;
            inst.set_option_string("vo", "gpu-next")?;
            inst.set_option_string("gpu-api", "d3d11")?;
            inst.set_option_string("gpu-context", "d3d11")?;
            let _ = inst.set_option_string("d3d11-flip", "yes");
            inst.set_option_string("osc", "no")?;
            inst.set_option_string("osd-level", "0")?;
            inst.set_option_string("input-default-bindings", "no")?;
            inst.set_option_string("input-vo-keyboard", "no")?;
        } else {
            inst.set_option_string("vo", "null")?;
        }

        // Обложки аудио достаёт mod-audio, поэтому отключаем видеопоток обложек внутри libmpv.
        inst.set_option_string("hwdec", "auto-safe")?;
        inst.set_option_string("keep-open", "yes")?;
        inst.set_option_string("audio-display", "no")?;
        // Имя аудиосессии в микшере Windows (WASAPI) и Linux (PipeWire/PulseAudio)
        let _ = inst.set_option_string("audio-client-name", "OPVS");
        let _ = inst.set_option_string("title", "${?media-title:${media-title} - }OPVS");
        // Ограничиваем кэш демуксера (в mpv по умолчанию ~150+50 MiB), чтобы срезать пик RAM на 1080p/4K
        let _ = inst.set_option_string("demuxer-max-bytes", "48MiB");
        let _ = inst.set_option_string("demuxer-max-back-bytes", "16MiB");
        // Базовая Hi-Fi гигиена тракта с момента старта ядра
        let _ = inst.set_option_string("replaygain-clip", "no");
        let _ = inst.set_option_string("gapless-audio", "yes");
        let _ = inst.request_log_messages("warn");

        let rc = unsafe { (inst.api.initialize)(inst.handle) };
        if rc < 0 {
            bail!("mpv_initialize: {}", inst.api.err_text(rc));
        }
        Ok(inst)
    }

    /// Создаёт headless-инстанс libmpv с заданными опциями (например, для encoding-режима `--o`).
    pub fn new_with_options(dll_path: &Path, options: &[(&str, &str)]) -> Result<Self> {
        let api = MpvLib::load_cached(dll_path)?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            bail!("mpv_create вернул NULL");
        }
        let inst = Self {
            handle,
            render_ctx: std::ptr::null_mut(),
            update_cb: std::ptr::null_mut(),
            api,
            file_loaded: Cell::new(false),
            load_epoch: Cell::new(0),
        };

        for (name, value) in options {
            inst.set_option_string(name, value)?;
        }

        let rc = unsafe { (inst.api.initialize)(inst.handle) };
        if rc < 0 {
            bail!("mpv_initialize: {}", inst.api.err_text(rc));
        }
        Ok(inst)
    }

    /// Создаёт headless-инстанс с обязательными и опциональными (best-effort) параметрами.
    pub fn new_with_soft_options(
        dll_path: &Path,
        required: &[(&str, &str)],
        optional: &[(&str, &str)],
    ) -> Result<Self> {
        let api = MpvLib::load_cached(dll_path)?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            bail!("mpv_create вернул NULL");
        }
        let inst = Self {
            handle,
            render_ctx: std::ptr::null_mut(),
            update_cb: std::ptr::null_mut(),
            api,
            file_loaded: Cell::new(false),
            load_epoch: Cell::new(0),
        };

        for (name, value) in required {
            inst.set_option_string(name, value)?;
        }
        for (name, value) in optional {
            let _ = inst.set_option_string(name, value);
        }

        let rc = unsafe { (inst.api.initialize)(inst.handle) };
        if rc < 0 {
            bail!("mpv_initialize: {}", inst.api.err_text(rc));
        }
        Ok(inst)
    }

    pub fn request_log_messages(&self, min_level: &str) -> Result<()> {
        let c_level = CString::new(min_level)?;
        let rc = unsafe { (self.api.request_log_messages)(self.handle, c_level.as_ptr()) };
        if rc < 0 {
            bail!(
                "mpv_request_log_messages({min_level}): {}",
                self.api.err_text(rc)
            );
        }
        Ok(())
    }

    pub fn init_sw_render<U>(&mut self, on_update: U) -> Result<()>
    where
        U: Fn() + Send + Sync + 'static,
    {
        self.destroy_render_context();

        let mut api_type = b"sw\0".to_vec();
        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_API_TYPE,
                data: api_type.as_mut_ptr().cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];

        let mut ctx: *mut MpvRenderContext = std::ptr::null_mut();
        let rc =
            unsafe { (self.api.render_context_create)(&mut ctx, self.handle, params.as_mut_ptr()) };
        if rc < 0 || ctx.is_null() {
            bail!("mpv_render_context_create(sw): {}", self.api.err_text(rc));
        }

        let boxed: Box<BoxedUpdateCb> = Box::new(Box::new(on_update));
        let raw_cb = Box::into_raw(boxed);
        unsafe {
            (self.api.render_context_set_update_callback)(
                ctx,
                Some(mpv_update_trampoline),
                raw_cb.cast::<c_void>(),
            );
        }

        self.render_ctx = ctx;
        self.update_cb = raw_cb;
        Ok(())
    }

    pub fn poll_render_update(&self) -> u64 {
        if self.render_ctx.is_null() {
            return 0;
        }
        unsafe { (self.api.render_context_update)(self.render_ctx) }
    }

    pub fn render_sw(&self, rgba_buf: &mut [u8], width: i32, height: i32) -> Result<()> {
        if self.render_ctx.is_null() {
            bail!("SW render context не инициализирован");
        }
        if width <= 0 || height <= 0 {
            bail!("Некорректный размер SW-буфера: {width}x{height}");
        }
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("SW stride overflow"))?;
        let expected = stride
            .checked_mul(height as usize)
            .ok_or_else(|| anyhow::anyhow!("SW buffer size overflow"))?;
        if rgba_buf.len() < expected {
            bail!("SW-буфер меньше требуемого размера");
        }

        let mut sw_size: [c_int; 2] = [width as c_int, height as c_int];
        let mut sw_format = b"rgba\0".to_vec();
        let mut sw_stride: usize = stride;
        let mut block_for_target: c_int = 0;

        let mut params = [
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_SW_SIZE,
                data: sw_size.as_mut_ptr().cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_SW_FORMAT,
                data: sw_format.as_mut_ptr().cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_SW_STRIDE,
                data: (&mut sw_stride as *mut usize).cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_SW_POINTER,
                data: rgba_buf.as_mut_ptr().cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&mut block_for_target as *mut c_int).cast::<c_void>(),
            },
            MpvRenderParam {
                param_type: MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];

        let rc = unsafe { (self.api.render_context_render)(self.render_ctx, params.as_mut_ptr()) };
        if rc < 0 {
            bail!("mpv_render_context_render(sw): {}", self.api.err_text(rc));
        }
        Ok(())
    }

    pub fn destroy_render_context(&mut self) {
        if !self.render_ctx.is_null() {
            unsafe {
                (self.api.render_context_set_update_callback)(
                    self.render_ctx,
                    None,
                    std::ptr::null_mut(),
                );
                (self.api.render_context_free)(self.render_ctx);
            }
            self.render_ctx = std::ptr::null_mut();
        }
        if !self.update_cb.is_null() {
            unsafe {
                drop(Box::from_raw(self.update_cb));
            }
            self.update_cb = std::ptr::null_mut();
        }
    }

    pub fn api_version(&self) -> (u32, u32) {
        let v = unsafe { (self.api.client_api_version)() };
        (v >> 16, v & 0xFFFF)
    }

    pub fn mpv_version(&self) -> Option<String> {
        self.get_property_string("mpv-version")
    }

    /// Сбрасывает флаг загрузки перед `loadfile` и дренирует старые события,
    /// чтобы не принять `eof-reached` прошлого файла за конец нового.
    pub fn prepare_file_load(&self) {
        self.drain_events();
        self.file_loaded.set(false);
        self.load_epoch.set(self.load_epoch.get().wrapping_add(1));
    }

    pub fn is_file_loaded(&self) -> bool {
        self.file_loaded.get()
    }

    pub fn load_epoch(&self) -> u64 {
        self.load_epoch.get()
    }

    pub fn set_option_string(&self, name: &str, value: &str) -> Result<()> {
        let c_name = CString::new(name)?;
        let c_val = CString::new(value)?;
        let rc =
            unsafe { (self.api.set_option_string)(self.handle, c_name.as_ptr(), c_val.as_ptr()) };
        if rc < 0 {
            bail!(
                "mpv_set_option_string({name}={value}): {}",
                self.api.err_text(rc)
            );
        }
        Ok(())
    }

    pub fn set_property_string(&self, name: &str, value: &str) -> Result<()> {
        let c_name = CString::new(name)?;
        let c_val = CString::new(value)?;
        let rc =
            unsafe { (self.api.set_property_string)(self.handle, c_name.as_ptr(), c_val.as_ptr()) };
        if rc < 0 {
            bail!(
                "mpv_set_property_string({name}={value}): {}",
                self.api.err_text(rc)
            );
        }
        Ok(())
    }

    pub fn set_property_flag(&self, name: &str, value: bool) -> Result<()> {
        let c_name = CString::new(name)?;
        let mut flag: c_int = if value { 1 } else { 0 };
        let rc = unsafe {
            (self.api.set_property)(
                self.handle,
                c_name.as_ptr(),
                MPV_FORMAT_FLAG,
                (&mut flag as *mut c_int).cast::<c_void>(),
            )
        };
        if rc < 0 {
            bail!("mpv_set_property({name}): {}", self.api.err_text(rc));
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn set_property_double(&self, name: &str, mut value: f64) -> Result<()> {
        let c_name = CString::new(name)?;
        let rc = unsafe {
            (self.api.set_property)(
                self.handle,
                c_name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                (&mut value as *mut f64).cast::<c_void>(),
            )
        };
        if rc < 0 {
            bail!("mpv_set_property({name}): {}", self.api.err_text(rc));
        }
        Ok(())
    }

    pub fn get_property_i64(&self, name: &str) -> Option<i64> {
        let c_name = CString::new(name).ok()?;
        let mut val: i64 = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                c_name.as_ptr(),
                MPV_FORMAT_INT64,
                (&mut val as *mut i64).cast::<c_void>(),
            )
        };
        if rc == 0 {
            Some(val)
        } else {
            None
        }
    }

    pub fn get_property_double(&self, name: &str) -> Option<f64> {
        let c_name = CString::new(name).ok()?;
        let mut val: f64 = 0.0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                c_name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                (&mut val as *mut f64).cast::<c_void>(),
            )
        };
        if rc == 0 {
            Some(val)
        } else {
            None
        }
    }

    pub fn get_property_flag(&self, name: &str) -> Option<bool> {
        let c_name = CString::new(name).ok()?;
        let mut val: c_int = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                c_name.as_ptr(),
                MPV_FORMAT_FLAG,
                (&mut val as *mut c_int).cast::<c_void>(),
            )
        };
        if rc == 0 {
            Some(val != 0)
        } else {
            None
        }
    }

    pub fn get_property_string(&self, name: &str) -> Option<String> {
        let c_name = CString::new(name).ok()?;
        let ptr = unsafe { (self.api.get_property_string)(self.handle, c_name.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { (self.api.free)(ptr.cast::<c_void>()) };
        Some(s)
    }

    pub fn wait_event_id(&self, timeout_sec: f64) -> c_int {
        unsafe {
            let ev = (self.api.wait_event)(self.handle, timeout_sec);
            if ev.is_null() {
                MPV_EVENT_NONE
            } else {
                (*ev).event_id
            }
        }
    }

    pub fn drain_events(&self) {
        unsafe {
            for _ in 0..256 {
                let ev = (self.api.wait_event)(self.handle, 0.0);
                if ev.is_null() || (*ev).event_id == MPV_EVENT_NONE {
                    break;
                }
                match (*ev).event_id {
                    MPV_EVENT_LOG_MESSAGE if !(*ev).data.is_null() => {
                        let msg = &*((*ev).data as *const MpvEventLogMessage);
                        let prefix = if msg.prefix.is_null() {
                            "mpv"
                        } else {
                            CStr::from_ptr(msg.prefix).to_str().unwrap_or("mpv")
                        };
                        let level = if msg.level.is_null() {
                            "warn"
                        } else {
                            CStr::from_ptr(msg.level).to_str().unwrap_or("warn")
                        };
                        let text = if msg.text.is_null() {
                            ""
                        } else {
                            CStr::from_ptr(msg.text).to_str().unwrap_or("").trim()
                        };
                        if !text.is_empty() {
                            if msg.log_level <= MPV_LOG_LEVEL_ERROR {
                                error!("libmpv[{prefix}] ({level}): {text}");
                            } else {
                                warn!("libmpv[{prefix}] ({level}): {text}");
                            }
                        }
                    }
                    MPV_EVENT_START_FILE => {
                        self.file_loaded.set(false);
                        self.load_epoch.set(self.load_epoch.get().wrapping_add(1));
                    }
                    MPV_EVENT_FILE_LOADED => {
                        self.file_loaded.set(true);
                    }
                    MPV_EVENT_END_FILE if !(*ev).data.is_null() => {
                        self.file_loaded.set(false);
                        let end = &*((*ev).data as *const MpvEventEndFile);
                        if end.reason == MPV_END_FILE_REASON_ERROR {
                            warn!(
                                code = end.error,
                                "libmpv end_file error: {}",
                                self.api.err_text(end.error)
                            );
                        }
                    }
                    MPV_EVENT_END_FILE => {
                        self.file_loaded.set(false);
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn command(&self, args: &[&str]) -> Result<()> {
        let c_args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a))
            .collect::<std::result::Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());

        let rc = unsafe { (self.api.command)(self.handle, ptrs.as_ptr()) };
        if rc < 0 {
            bail!("mpv_command({args:?}): {}", self.api.err_text(rc));
        }
        Ok(())
    }

    pub fn command_async(&self, args: &[&str]) -> Result<()> {
        self.drain_events();
        let c_args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a))
            .collect::<std::result::Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());

        let rc = unsafe { (self.api.command_async)(self.handle, 0, ptrs.as_ptr()) };
        if rc < 0 {
            bail!("mpv_command_async({args:?}): {}", self.api.err_text(rc));
        }
        Ok(())
    }
}

impl Drop for MpvInstance {
    fn drop(&mut self) {
        self.destroy_render_context();
        if !self.handle.is_null() {
            unsafe { (self.api.terminate_destroy)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}
