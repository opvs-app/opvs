use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, UNIX_EPOCH};

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, RgbaImage};
use mod_audio::read_audio_cover_only;
use mod_library::indexer::path_key;
use opvs_ui::LibraryItem;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slint::{Image, Model, VecModel};
use tracing::{debug, warn};

use crate::audio_bridge::rgba_to_slint_image;

const THUMB_MAX_DIM: u32 = 320;
const THUMB_JPEG_QUALITY: u8 = 82;
const MAX_GPU_THUMBS: usize = 96;
const VISIBLE_BUFFER_ITEMS: usize = 12;
const MAX_APPLY_PER_TICK: usize = 8;
const MAX_FAILED_KEYS: usize = 4096;
const MAX_DISK_ENTRIES: usize = 2500;
const MAX_DISK_BYTES: u64 = 64 * 1024 * 1024;
const INDEX_SAVE_BATCH: usize = 16;
const INDEX_SAVE_INTERVAL: Duration = Duration::from_secs(3);
const INDEX_FILE_NAME: &str = "index.json";
const THUMB_CACHE_VERSION: u32 = 1;

const SCROLL_DEBOUNCE_MS: u64 = 140;
const FAST_SCROLL_INTERVAL_MS: u64 = 110;
const FAST_SCROLL_JUMP_ITEMS: usize = 36;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ThumbCacheStats {
    pub(crate) entries: usize,
    pub(crate) disk_bytes: u64,
    pub(crate) gpu_loaded: usize,
    pub(crate) gpu_limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskEntry {
    file_name: String,
    mtime_secs: u64,
    file_size: u64,
    bytes: u64,
    last_used: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskIndexFile {
    version: u32,
    entries: HashMap<String, DiskEntry>,
}

struct ThumbDiskCache {
    dir: PathBuf,
    entries: HashMap<String, DiskEntry>,
    total_bytes: u64,
    max_entries: usize,
    max_bytes: u64,
    clock: u64,
    dirty_count: usize,
    last_save: Instant,
}

impl ThumbDiskCache {
    fn open(dir: PathBuf) -> Self {
        Self::open_with_limits(dir, MAX_DISK_ENTRIES, MAX_DISK_BYTES)
    }

    fn open_with_limits(dir: PathBuf, max_entries: usize, max_bytes: u64) -> Self {
        let index_path = dir.join(INDEX_FILE_NAME);
        let mut entries = HashMap::new();
        let mut total_bytes = 0u64;
        let mut clock = 0u64;

        if let Ok(raw) = fs::read_to_string(&index_path) {
            if let Ok(parsed) = serde_json::from_str::<DiskIndexFile>(&raw) {
                if parsed.version == THUMB_CACHE_VERSION {
                    for (k, v) in parsed.entries {
                        if dir.join(&v.file_name).is_file() {
                            total_bytes = total_bytes.saturating_add(v.bytes);
                            clock = clock.max(v.last_used);
                            entries.insert(k, v);
                        }
                    }
                }
            }
        }

        let mut cache = Self {
            dir,
            entries,
            total_bytes,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(16 * 1024),
            clock,
            dirty_count: 0,
            last_save: Instant::now(),
        };
        cache.evict_if_needed();
        cache
    }

    fn stats(&self) -> (usize, u64) {
        let index_bytes = fs::metadata(self.dir.join(INDEX_FILE_NAME))
            .map(|m| m.len())
            .unwrap_or(0);
        (
            self.entries.len(),
            self.total_bytes.saturating_add(index_bytes),
        )
    }

    fn get(&mut self, key: &str, mtime_secs: u64, file_size: u64) -> Option<Vec<u8>> {
        let file_name = {
            let entry = self.entries.get(key)?;
            if entry.mtime_secs != mtime_secs || entry.file_size != file_size {
                return None;
            }
            entry.file_name.clone()
        };

        let path = self.dir.join(&file_name);
        match fs::read(&path) {
            Ok(bytes) => {
                self.clock = self.clock.saturating_add(1);
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.last_used = self.clock;
                }
                self.dirty_count += 1;
                self.maybe_save_index(false);
                Some(bytes)
            }
            Err(_) => {
                if let Some(removed) = self.entries.remove(key) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                    self.dirty_count += 1;
                    self.maybe_save_index(false);
                }
                None
            }
        }
    }

    fn put(&mut self, key: &str, mtime_secs: u64, file_size: u64, jpeg_bytes: &[u8]) {
        if jpeg_bytes.is_empty() {
            return;
        }
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }

        let file_name = make_thumb_filename(key, mtime_secs, file_size);
        let dst = self.dir.join(&file_name);
        let tmp = self.dir.join(format!("{file_name}.tmp"));
        if fs::write(&tmp, jpeg_bytes).is_err() {
            let _ = fs::remove_file(&tmp);
            return;
        }
        if fs::rename(&tmp, &dst).is_err() {
            let _ = fs::remove_file(&dst);
            if fs::rename(&tmp, &dst).is_err() {
                let _ = fs::remove_file(&tmp);
                return;
            }
        }

        if let Some(prev) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            if prev.file_name != file_name {
                let _ = fs::remove_file(self.dir.join(&prev.file_name));
            }
        }

        let bytes = jpeg_bytes.len() as u64;
        self.clock = self.clock.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key.to_string(),
            DiskEntry {
                file_name,
                mtime_secs,
                file_size,
                bytes,
                last_used: self.clock,
            },
        );
        self.evict_if_needed();
        self.dirty_count += 1;
        self.maybe_save_index(false);
    }

    fn evict_if_needed(&mut self) {
        if self.entries.len() <= self.max_entries && self.total_bytes <= self.max_bytes {
            return;
        }

        let mut victims: Vec<(u64, String)> = self
            .entries
            .iter()
            .map(|(k, v)| (v.last_used, k.clone()))
            .collect();
        victims.sort_by_key(|(ts, _)| *ts);

        for (_, k) in victims {
            if self.entries.len() <= self.max_entries && self.total_bytes <= self.max_bytes {
                break;
            }
            if let Some(removed) = self.entries.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                let _ = fs::remove_file(self.dir.join(&removed.file_name));
            }
        }
    }

    fn maybe_save_index(&mut self, force: bool) {
        if self.dirty_count == 0 {
            return;
        }
        if !force
            && self.dirty_count < INDEX_SAVE_BATCH
            && self.last_save.elapsed() < INDEX_SAVE_INTERVAL
        {
            return;
        }
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }

        let payload = DiskIndexFile {
            version: THUMB_CACHE_VERSION,
            entries: self.entries.clone(),
        };
        if let Ok(json) = serde_json::to_string(&payload) {
            let dst = self.dir.join(INDEX_FILE_NAME);
            let tmp = self.dir.join("index.json.tmp");
            if fs::write(&tmp, json).is_ok() && fs::rename(&tmp, &dst).is_err() {
                let _ = fs::remove_file(&dst);
                let _ = fs::rename(&tmp, &dst);
            }
        }
        self.dirty_count = 0;
        self.last_save = Instant::now();
    }

    fn clear(&mut self) -> (usize, u64) {
        let prev = self.stats();
        self.entries.clear();
        self.total_bytes = 0;
        self.dirty_count = 0;
        self.last_save = Instant::now();

        if let Ok(rd) = fs::read_dir(&self.dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        prev
    }
}

fn make_thumb_filename(key: &str, mtime_secs: u64, file_size: u64) -> String {
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    h.update(b"|");
    h.update(mtime_secs.to_le_bytes());
    h.update(file_size.to_le_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(36);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex.push_str(".jpg");
    hex
}

fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

fn encode_rgba_to_jpeg(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let px_count = (width as usize).checked_mul(height as usize)?;
    if rgba.len() != px_count.checked_mul(4)? {
        return None;
    }

    let mut rgb = Vec::with_capacity(px_count * 3);
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3] as u32;
        if a == 255 {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        } else {
            // Композитим прозрачность на тёмный фон карточки (#14141a)
            let inv = 255 - a;
            rgb.push(((px[0] as u32 * a + 20 * inv) / 255) as u8);
            rgb.push(((px[1] as u32 * a + 20 * inv) / 255) as u8);
            rgb.push(((px[2] as u32 * a + 26 * inv) / 255) as u8);
        }
    }

    let mut out = Vec::with_capacity(12 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut out, THUMB_JPEG_QUALITY);
    enc.encode(&rgb, width, height, ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

fn decode_jpeg_to_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_shell_path(raw: &Path) -> Option<String> {
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        fs::canonicalize(raw).ok()?
    };
    let s = abs.to_string_lossy();
    let stripped = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    };
    let win_path = stripped.replace('/', "\\");
    if win_path.is_empty() {
        None
    } else {
        Some(win_path)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn bgra_to_rgba_opaque_safe(bgra: &[u8]) -> Vec<u8> {
    let pixels = bgra.as_chunks::<4>().0;
    let has_alpha = pixels.iter().any(|px| px[3] != 0);
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in pixels {
        let a = if has_alpha { px[3] } else { 255 };
        rgba.push(px[2]);
        rgba.push(px[1]);
        rgba.push(px[0]);
        rgba.push(a);
    }
    rgba
}

#[cfg(windows)]
fn extract_shell_video_thumb(path: &Path, target_dim: u32) -> Option<(u32, u32, Vec<u8>)> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    };
    use windows::Win32::System::Com::IBindCtx;
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
        SIIGBF_THUMBNAILONLY,
    };
    use windows_core::PCWSTR;

    struct HBitmapGuard(HBITMAP);
    impl Drop for HBitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(self.0 .0));
                }
            }
        }
    }

    struct DcGuard(HDC);
    impl Drop for DcGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteDC(self.0);
                }
            }
        }
    }

    let win_path = normalize_shell_path(path)?;
    let wide: Vec<u16> = std::ffi::OsStr::new(&win_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let side = target_dim.clamp(64, 512) as i32;

    let (w, h, bgra) = unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR::from_raw(wide.as_ptr()), None::<&IBindCtx>).ok()?;

        let hbmp = factory
            .GetImage(
                SIZE { cx: side, cy: side },
                SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
            )
            .ok()?;
        let _hbmp_guard = HBitmapGuard(hbmp);

        let mut bm = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(hbmp.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut c_void),
        );
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }

        let w = bm.bmWidth as u32;
        let h = bm.bmHeight as u32;
        let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let mut bgra = vec![0u8; byte_len];

        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        let _dc_guard = DcGuard(hdc);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };

        let scanlines = GetDIBits(
            hdc,
            hbmp,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if scanlines == 0 {
            return None;
        }
        (w, h, bgra)
    };

    let rgba = bgra_to_rgba_opaque_safe(&bgra);
    if w > target_dim || h > target_dim {
        let img = RgbaImage::from_raw(w, h, rgba)?;
        let resized = DynamicImage::ImageRgba8(img)
            .thumbnail(target_dim, target_dim)
            .to_rgba8();
        return Some((resized.width(), resized.height(), resized.into_raw()));
    }
    Some((w, h, rgba))
}

#[cfg(not(windows))]
fn extract_shell_video_thumb(_path: &Path, _target_dim: u32) -> Option<(u32, u32, Vec<u8>)> {
    None
}

fn is_fast_scroll_event(jump_items: usize, since_prev: Option<Duration>) -> bool {
    if jump_items >= FAST_SCROLL_JUMP_ITEMS {
        return true;
    }
    jump_items > 0
        && since_prev
            .map(|d| d < Duration::from_millis(FAST_SCROLL_INTERVAL_MS))
            .unwrap_or(false)
}

fn map_global_to_local_window(
    vis_start: usize,
    vis_end: usize,
    window_offset: usize,
    model_len: usize,
) -> (usize, usize, usize, usize) {
    if model_len == 0 {
        return (0, 0, 0, 0);
    }
    let g_lo = vis_start.saturating_sub(VISIBLE_BUFFER_ITEMS);
    let g_hi = vis_end.max(vis_start).saturating_add(VISIBLE_BUFFER_ITEMS);

    let local_lo = g_lo.saturating_sub(window_offset).min(model_len);
    let mut local_hi = g_hi.saturating_sub(window_offset).min(model_len);
    if local_hi.saturating_sub(local_lo) > MAX_GPU_THUMBS {
        local_hi = local_lo + MAX_GPU_THUMBS;
    }

    let vis_lo = vis_start.saturating_sub(window_offset).min(model_len);
    let vis_hi = vis_end
        .max(vis_start)
        .saturating_sub(window_offset)
        .min(model_len);
    (local_lo, local_hi, vis_lo, vis_hi)
}

struct ThumbJob {
    gen: u64,
    key: String,
    path: PathBuf,
    is_audio: bool,
}

struct ThumbReady {
    gen: u64,
    key: String,
    pixels: Option<(u32, u32, Vec<u8>)>,
}

#[derive(Default)]
struct WorkerQueue {
    pending: VecDeque<ThumbJob>,
    shutdown: bool,
}

struct GpuThumbEntry {
    image: Image,
    last_touch: u64,
}

/// Управляет ленивой фоновой подгрузкой превью видео (Win32 Shell API) и аудио-обложек,
/// дисковым LRU-кэшем, защитой от кэширования при быстром скролле и жёстким лимитом GPU-текстур.
pub(crate) struct ThumbManager {
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    queue_gen: Arc<AtomicU64>,
    active_gen: u64,
    disk_cache: Arc<Mutex<ThumbDiskCache>>,
    ready_rx: Receiver<ThumbReady>,
    worker: Option<JoinHandle<()>>,
    gpu_cache: HashMap<String, GpuThumbEntry>,
    gpu_clock: u64,
    in_flight: HashSet<String>,
    failed_keys: HashSet<String>,
    window_offset: usize,
    visible_start: usize,
    visible_end: usize,
    last_scroll_at: Option<Instant>,
    debounce_until: Option<Instant>,
}

impl ThumbManager {
    pub(crate) fn new(cache_dir: PathBuf) -> Self {
        let disk_cache = Arc::new(Mutex::new(ThumbDiskCache::open(cache_dir)));
        let queue = Arc::new((Mutex::new(WorkerQueue::default()), Condvar::new()));
        let queue_gen = Arc::new(AtomicU64::new(1));
        let (ready_tx, ready_rx) = mpsc::channel::<ThumbReady>();

        let q_bg = Arc::clone(&queue);
        let gen_bg = Arc::clone(&queue_gen);
        let disk_bg = Arc::clone(&disk_cache);
        let worker = std::thread::Builder::new()
            .name("opvs-thumb-worker".into())
            .spawn(move || run_thumb_worker(q_bg, gen_bg, disk_bg, ready_tx))
            .ok();

        Self {
            queue,
            queue_gen,
            active_gen: 1,
            disk_cache,
            ready_rx,
            worker,
            gpu_cache: HashMap::new(),
            gpu_clock: 0,
            in_flight: HashSet::new(),
            failed_keys: HashSet::new(),
            window_offset: 0,
            visible_start: 0,
            visible_end: 24,
            last_scroll_at: None,
            debounce_until: None,
        }
    }

    /// Возвращает уже загруженную GPU-текстуру (если она в кэше) для бесшовного ребилда окна.
    pub(crate) fn cached_image(&mut self, key: &str) -> Option<Image> {
        let entry = self.gpu_cache.get_mut(key)?;
        self.gpu_clock = self.gpu_clock.saturating_add(1);
        entry.last_touch = self.gpu_clock;
        Some(entry.image.clone())
    }

    /// Вызывается при скролле Библиотеки (глобальные индексы `start..end` и смещение окна модели).
    /// При быстром скролле отменяет фоновую загрузку и откладывает её на `SCROLL_DEBOUNCE_MS`,
    /// не нагружая диск и Shell API промежуточными карточками.
    pub(crate) fn set_visible_range(
        &mut self,
        start: usize,
        end: usize,
        window_offset: usize,
        model: &VecModel<LibraryItem>,
    ) {
        let end = end.max(start);
        if self.visible_start == start
            && self.visible_end == end
            && self.window_offset == window_offset
        {
            return;
        }

        let jump = start.abs_diff(self.visible_start);
        let now = Instant::now();
        let since_prev = self
            .last_scroll_at
            .map(|t| now.saturating_duration_since(t));
        self.last_scroll_at = Some(now);

        self.visible_start = start;
        self.visible_end = end;
        self.window_offset = window_offset;

        // Готовые GPU-текстуры подставляем мгновенно даже во время быстрого скролла
        let active_keys = self.apply_cached_gpu_to_window(model);
        self.evict_gpu_overflow(model, &active_keys);

        if is_fast_scroll_event(jump, since_prev) {
            self.cancel_pending_generation();
            self.debounce_until = Some(now + Duration::from_millis(SCROLL_DEBOUNCE_MS));
        } else {
            self.debounce_until = None;
            self.dispatch_visible_jobs(model);
        }
    }

    /// Немедленная синхронизация окна после смены фильтра, папки или поискового запроса.
    pub(crate) fn sync_window_immediate(
        &mut self,
        window_offset: usize,
        vis_start: usize,
        vis_end: usize,
        model: &VecModel<LibraryItem>,
    ) {
        self.window_offset = window_offset;
        self.visible_start = vis_start;
        self.visible_end = vis_end.max(vis_start);
        self.last_scroll_at = None;
        self.debounce_until = None;
        self.cancel_pending_generation();
        self.dispatch_visible_jobs(model);
    }

    /// Тик из 35-мс таймера: запускает отложенную загрузку после остановки быстрого скролла
    /// и применяет готовые текстуры точечно через `set_row_data`.
    pub(crate) fn tick(&mut self, model: &VecModel<LibraryItem>) {
        if let Some(due) = self.debounce_until {
            if Instant::now() >= due {
                self.debounce_until = None;
                self.dispatch_visible_jobs(model);
            }
        }
        self.drain_ready(model);
    }

    fn cancel_pending_generation(&mut self) {
        self.active_gen = self.active_gen.wrapping_add(1).max(1);
        self.queue_gen.store(self.active_gen, Ordering::Release);
        {
            let (lock, _) = &*self.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.pending.clear();
        }
        self.in_flight.clear();
    }

    fn apply_cached_gpu_to_window(&mut self, model: &VecModel<LibraryItem>) -> HashSet<String> {
        let model_len = model.row_count();
        let (local_lo, local_hi, _, _) = map_global_to_local_window(
            self.visible_start,
            self.visible_end,
            self.window_offset,
            model_len,
        );
        let mut active_keys = HashSet::with_capacity(local_hi.saturating_sub(local_lo));
        for i in local_lo..local_hi {
            let Some(mut item) = model.row_data(i) else {
                continue;
            };
            let raw_path = item.path.as_str();
            if raw_path.is_empty() {
                continue;
            }
            let key = path_key(raw_path);
            active_keys.insert(key.clone());
            if let Some(entry) = self.gpu_cache.get_mut(&key) {
                self.gpu_clock = self.gpu_clock.saturating_add(1);
                entry.last_touch = self.gpu_clock;
                if !item.has_thumb {
                    item.thumb = entry.image.clone();
                    item.has_thumb = true;
                    model.set_row_data(i, item);
                }
            }
        }
        active_keys
    }

    fn dispatch_visible_jobs(&mut self, model: &VecModel<LibraryItem>) {
        let model_len = model.row_count();
        if model_len == 0 {
            self.replace_worker_queue(Vec::new());
            return;
        }

        let (local_lo, local_hi, vis_lo, vis_hi) = map_global_to_local_window(
            self.visible_start,
            self.visible_end,
            self.window_offset,
            model_len,
        );

        let mut active_keys = HashSet::with_capacity(local_hi.saturating_sub(local_lo));
        let mut jobs_primary = Vec::new();
        let mut jobs_buffer = Vec::new();
        let mut queued_keys = HashSet::new();
        let gen = self.active_gen;

        for i in local_lo..local_hi {
            let Some(mut item) = model.row_data(i) else {
                continue;
            };
            let raw_path = item.path.as_str();
            if raw_path.is_empty() {
                continue;
            }
            let key = path_key(raw_path);
            active_keys.insert(key.clone());

            if let Some(entry) = self.gpu_cache.get_mut(&key) {
                self.gpu_clock = self.gpu_clock.saturating_add(1);
                entry.last_touch = self.gpu_clock;
                if !item.has_thumb {
                    item.thumb = entry.image.clone();
                    item.has_thumb = true;
                    model.set_row_data(i, item);
                }
                continue;
            }

            if self.failed_keys.contains(&key)
                || self.in_flight.contains(&key)
                || !queued_keys.insert(key.clone())
            {
                continue;
            }

            let job = ThumbJob {
                gen,
                key,
                path: PathBuf::from(raw_path),
                is_audio: item.is_audio,
            };
            if i >= vis_lo && i < vis_hi {
                jobs_primary.push(job);
            } else {
                jobs_buffer.push(job);
            }
        }

        jobs_primary.extend(jobs_buffer);
        self.replace_worker_queue(jobs_primary);
        self.evict_gpu_overflow(model, &active_keys);
    }

    fn replace_worker_queue(&mut self, jobs: Vec<ThumbJob>) {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        for dropped in q.pending.drain(..) {
            self.in_flight.remove(&dropped.key);
        }
        for job in jobs {
            self.in_flight.insert(job.key.clone());
            q.pending.push_back(job);
        }
        if !q.pending.is_empty() {
            cvar.notify_one();
        }
    }

    fn drain_ready(&mut self, model: &VecModel<LibraryItem>) {
        let model_len = model.row_count();
        let (local_lo, local_hi, _, _) = map_global_to_local_window(
            self.visible_start,
            self.visible_end,
            self.window_offset,
            model_len,
        );

        let mut applied = 0usize;
        let mut touched_gpu = false;

        while applied < MAX_APPLY_PER_TICK {
            let Ok(msg) = self.ready_rx.try_recv() else {
                break;
            };
            if msg.gen != self.active_gen {
                // Устаревший результат от предыдущего быстрого скролла — отбрасываем
                continue;
            }
            self.in_flight.remove(&msg.key);

            let Some((w, h, rgba)) = msg.pixels else {
                if self.failed_keys.len() >= MAX_FAILED_KEYS {
                    self.failed_keys.clear();
                }
                self.failed_keys.insert(msg.key);
                continue;
            };

            let mut matching_rows = Vec::new();
            for i in local_lo..local_hi {
                if let Some(item) = model.row_data(i) {
                    if path_key(item.path.as_str()) == msg.key {
                        matching_rows.push(i);
                    }
                }
            }
            if matching_rows.is_empty() {
                continue;
            }

            let Some(img) = rgba_to_slint_image(&rgba, w, h) else {
                continue;
            };

            self.gpu_clock = self.gpu_clock.saturating_add(1);
            self.gpu_cache.insert(
                msg.key,
                GpuThumbEntry {
                    image: img.clone(),
                    last_touch: self.gpu_clock,
                },
            );
            touched_gpu = true;

            for row_idx in matching_rows {
                if let Some(mut item) = model.row_data(row_idx) {
                    item.thumb = img.clone();
                    item.has_thumb = true;
                    model.set_row_data(row_idx, item);
                }
            }
            applied += 1;
        }

        if touched_gpu && self.gpu_cache.len() > MAX_GPU_THUMBS {
            let mut active_keys = HashSet::with_capacity(local_hi.saturating_sub(local_lo));
            for i in local_lo..local_hi {
                if let Some(item) = model.row_data(i) {
                    if !item.path.is_empty() {
                        active_keys.insert(path_key(item.path.as_str()));
                    }
                }
            }
            self.evict_gpu_overflow(model, &active_keys);
        }
    }

    fn evict_gpu_overflow(&mut self, model: &VecModel<LibraryItem>, active_keys: &HashSet<String>) {
        if self.gpu_cache.len() <= MAX_GPU_THUMBS {
            return;
        }

        let mut victims: Vec<(u64, String)> = self
            .gpu_cache
            .iter()
            .filter(|(k, _)| !active_keys.contains(*k))
            .map(|(k, v)| (v.last_touch, k.clone()))
            .collect();
        victims.sort_by_key(|(ts, _)| *ts);

        let mut evicted = HashSet::new();
        for (_, k) in victims {
            if self.gpu_cache.len() <= MAX_GPU_THUMBS {
                break;
            }
            self.gpu_cache.remove(&k);
            evicted.insert(k);
        }

        if evicted.is_empty() {
            return;
        }

        let total = model.row_count();
        for i in 0..total {
            if let Some(mut item) = model.row_data(i) {
                if item.has_thumb && evicted.contains(&path_key(item.path.as_str())) {
                    item.has_thumb = false;
                    item.thumb = Image::default();
                    model.set_row_data(i, item);
                }
            }
        }
    }

    pub(crate) fn cache_stats(&self) -> ThumbCacheStats {
        let (entries, disk_bytes) = self
            .disk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats();
        ThumbCacheStats {
            entries,
            disk_bytes,
            gpu_loaded: self.gpu_cache.len(),
            gpu_limit: MAX_GPU_THUMBS,
        }
    }

    /// Очищает дисковый кэш превью, GPU-текстуры и негативный кэш (подключается к F12 «Очистить кэш»).
    pub(crate) fn clear_cache(&mut self, model: &VecModel<LibraryItem>) -> (usize, u64) {
        self.debounce_until = None;
        self.cancel_pending_generation();
        while self.ready_rx.try_recv().is_ok() {}
        self.failed_keys.clear();
        self.gpu_cache.clear();

        let total = model.row_count();
        for i in 0..total {
            if let Some(mut item) = model.row_data(i) {
                if item.has_thumb {
                    item.has_thumb = false;
                    item.thumb = Image::default();
                    model.set_row_data(i, item);
                }
            }
        }

        self.disk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear()
    }

    pub(crate) fn shutdown(&mut self) {
        self.queue_gen.store(0, Ordering::Release);
        {
            let (lock, cvar) = &*self.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.pending.clear();
            q.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.disk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .maybe_save_index(true);
    }
}

impl Drop for ThumbManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_thumb_worker(
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    queue_gen: Arc<AtomicU64>,
    disk_cache: Arc<Mutex<ThumbDiskCache>>,
    ready_tx: Sender<ThumbReady>,
) {
    #[cfg(windows)]
    let com_initialized = unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() {
            warn!(?hr, "thumb_bridge: CoInitializeEx(STA) вернул ошибку");
        }
        hr.is_ok()
    };

    loop {
        let job = {
            let (lock, cvar) = &*queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            while q.pending.is_empty() && !q.shutdown {
                q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            if q.shutdown {
                break;
            }
            q.pending.pop_front()
        };

        let Some(job) = job else {
            continue;
        };

        if queue_gen.load(Ordering::Acquire) != job.gen {
            continue;
        }

        let pixels = resolve_thumb(&job, &queue_gen, &disk_cache);
        if queue_gen.load(Ordering::Acquire) != job.gen {
            continue;
        }

        if ready_tx
            .send(ThumbReady {
                gen: job.gen,
                key: job.key,
                pixels,
            })
            .is_err()
        {
            break;
        }
    }

    disk_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .maybe_save_index(true);

    #[cfg(windows)]
    if com_initialized {
        unsafe {
            windows::Win32::System::Com::CoUninitialize();
        }
    }
}

fn resolve_thumb(
    job: &ThumbJob,
    queue_gen: &AtomicU64,
    disk_cache: &Arc<Mutex<ThumbDiskCache>>,
) -> Option<(u32, u32, Vec<u8>)> {
    if queue_gen.load(Ordering::Acquire) != job.gen {
        return None;
    }

    let (mtime_secs, file_size) = file_stamp(&job.path)?;

    // 1. Быстрая проверка дискового LRU-кэша
    let cached_jpeg = disk_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&job.key, mtime_secs, file_size);
    if let Some(jpeg) = cached_jpeg {
        if queue_gen.load(Ordering::Acquire) != job.gen {
            return None;
        }
        if let Some(decoded) = decode_jpeg_to_rgba(&jpeg) {
            return Some(decoded);
        }
    }

    if queue_gen.load(Ordering::Acquire) != job.gen {
        return None;
    }

    // 2. Извлечение: аудио-обложка через mod-audio, видео — через нативный Win32 Shell API
    let extracted = if job.is_audio {
        read_audio_cover_only(&job.path, THUMB_MAX_DIM).map(|c| (c.width, c.height, c.rgba))
    } else {
        extract_shell_video_thumb(&job.path, THUMB_MAX_DIM)
    };

    // Если пока извлекали, пользователь улетел скроллом — не тратим диск и кэш
    if queue_gen.load(Ordering::Acquire) != job.gen {
        return None;
    }

    let (w, h, rgba) = match extracted {
        Some(v) => v,
        None => {
            debug!(file = %job.path.display(), "Превью недоступно, оставляем градиент");
            return None;
        }
    };

    // 3. Сохраняем компактный JPEG в дисковый LRU-кэш
    if let Some(jpeg) = encode_rgba_to_jpeg(&rgba, w, h) {
        if queue_gen.load(Ordering::Acquire) == job.gen {
            disk_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(&job.key, mtime_secs, file_size, &jpeg);
        }
    }

    Some((w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("opvs_thumb_cache_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn disk_cache_lru_eviction_and_reload() {
        let dir = temp_cache_dir("lru");
        let rgba = [180u8, 60, 40, 255].repeat(16);
        let jpeg = encode_rgba_to_jpeg(&rgba, 4, 4).expect("encode jpeg");

        {
            let mut cache = ThumbDiskCache::open_with_limits(dir.clone(), 2, 1024 * 1024);
            cache.put("k1", 10, 100, &jpeg);
            cache.put("k2", 20, 200, &jpeg);
            // Трогаем k1, чтобы k2 стал самым старым
            assert!(cache.get("k1", 10, 100).is_some());
            cache.put("k3", 30, 300, &jpeg);
            cache.maybe_save_index(true);

            assert_eq!(cache.entries.len(), 2);
            assert!(cache.entries.contains_key("k1"));
            assert!(cache.entries.contains_key("k3"));
            assert!(!cache.entries.contains_key("k2"));
        }

        // Переоткрытие с диска + проверка инвалидации при смене mtime
        {
            let mut reloaded = ThumbDiskCache::open_with_limits(dir.clone(), 2, 1024 * 1024);
            assert_eq!(reloaded.entries.len(), 2);
            assert!(reloaded.get("k1", 10, 100).is_some());
            assert!(reloaded.get("k1", 11, 100).is_none());
            let (prev_n, prev_b) = reloaded.clear();
            assert_eq!(prev_n, 2);
            assert!(prev_b > 0);
            assert_eq!(reloaded.entries.len(), 0);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_shell_path_strips_verbatim_and_slashes() {
        let p = Path::new(r"\\?\F:/Movies/Test/clip.mkv");
        assert_eq!(
            normalize_shell_path(p).as_deref(),
            Some(r"F:\Movies\Test\clip.mkv")
        );

        let unc = Path::new(r"\\?\UNC\server\share/clip.mp4");
        assert_eq!(
            normalize_shell_path(unc).as_deref(),
            Some(r"\\server\share\clip.mp4")
        );
    }

    #[test]
    fn bgra_to_rgba_fixes_zero_alpha_channel() {
        let bgra = [10u8, 20, 30, 0, 40, 50, 60, 0];
        let rgba = bgra_to_rgba_opaque_safe(&bgra);
        assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        let bgra_a = [10u8, 20, 30, 128, 40, 50, 60, 255];
        let rgba_a = bgra_to_rgba_opaque_safe(&bgra_a);
        assert_eq!(rgba_a, vec![30, 20, 10, 128, 60, 50, 40, 255]);
    }

    #[test]
    fn fast_scroll_and_local_window_mapping() {
        assert!(!is_fast_scroll_event(6, Some(Duration::from_millis(300))));
        assert!(is_fast_scroll_event(6, Some(Duration::from_millis(40))));
        assert!(is_fast_scroll_event(50, Some(Duration::from_secs(5))));
        assert!(!is_fast_scroll_event(0, Some(Duration::from_millis(10))));

        // Глобальное окно 100..220 (model_len=120), видимы 130..160
        let (lo, hi, vlo, vhi) = map_global_to_local_window(130, 160, 100, 120);
        assert_eq!((vlo, vhi), (30, 60));
        assert_eq!((lo, hi), (18, 72));
    }
}
