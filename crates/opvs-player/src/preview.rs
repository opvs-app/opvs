use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::find_libmpv_dll;
use crate::mpv_ffi::{
    MpvInstance, MPV_EVENT_END_FILE, MPV_EVENT_FILE_LOADED, MPV_EVENT_NONE,
    MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_SHUTDOWN, MPV_RENDER_UPDATE_FRAME,
};

const PREVIEW_MAX_WIDTH: u32 = 280;
const PREVIEW_MAX_HEIGHT: u32 = 176;
const PREVIEW_DEBOUNCE_MS: u64 = 85;
const PREVIEW_FRAME_CACHE_LIMIT: usize = 48;
const IDLE_RELEASE_SECS: u64 = 45;
const LOAD_WAIT_MS: u64 = 1600;
const SEEK_WAIT_MS: u64 = 650;

/// Готовый кадр превью таймлайна в формате RGBA8.
#[derive(Debug, Clone)]
pub struct ScrubPreviewFrame {
    pub generation: u64,
    pub bucket: u64,
    pub time_sec: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct PreviewRequest {
    generation: u64,
    path: PathBuf,
    bucket: u64,
    time_sec: f64,
    due_at: Instant,
}

#[derive(Default)]
struct WorkerShared {
    pending: Option<PreviewRequest>,
    active_generation: u64,
    release_player: bool,
    shutdown: bool,
}

struct CachedPreviewFrame {
    frame: ScrubPreviewFrame,
    last_touch: u64,
}

enum WorkerEvent {
    Ready(ScrubPreviewFrame),
    Failed { generation: u64, bucket: u64 },
}

/// Легковесный фоновый экстрактор кадров таймлайна на отдельном SW-инстансе `libmpv`
/// (`ao=null`, `aid=no`, `sid=no`, `hr-seek=no`, дебаунс 85 мс, LRU-кэш на 48 кадров, автовыгрузка).
pub struct ScrubPreviewEngine {
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    ready_rx: Receiver<WorkerEvent>,
    worker: Option<JoinHandle<()>>,
    generation: u64,
    active_path: Option<PathBuf>,
    last_requested: Option<(u64, u64)>, // (generation, bucket)
    frame_cache: HashMap<u64, CachedPreviewFrame>,
    cache_clock: u64,
}

impl ScrubPreviewEngine {
    pub fn new() -> Self {
        let shared = Arc::new((Mutex::new(WorkerShared::default()), Condvar::new()));
        let (ready_tx, ready_rx) = mpsc::channel::<WorkerEvent>();

        let worker = find_libmpv_dll().and_then(|dll_path| {
            let shared_bg = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("opvs-scrub-preview".into())
                .spawn(move || run_preview_worker(dll_path, shared_bg, ready_tx))
                .ok()
        });

        Self {
            shared,
            ready_rx,
            worker,
            generation: 1,
            active_path: None,
            last_requested: None,
            frame_cache: HashMap::new(),
            cache_clock: 0,
        }
    }

    /// Запрашивает превью кадра для `path` на отметке `time_sec`.
    /// При попадании в RAM-кэш возвращает кадр мгновенно (`Some`),
    /// при промахе ставит дебаунс-задачу в фоновый `libmpv` и возвращает `None`.
    pub fn request(
        &mut self,
        path: &Path,
        time_sec: f64,
        duration_sec: f64,
    ) -> Option<ScrubPreviewFrame> {
        if self.worker.is_none() || !duration_sec.is_finite() || duration_sec <= 0.2 {
            return None;
        }

        if self.active_path.as_deref() != Some(path) {
            self.active_path = Some(path.to_path_buf());
            self.frame_cache.clear();
            self.last_requested = None;
            self.generation = self.generation.wrapping_add(1).max(1);
            let (lock, _) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.active_generation = self.generation;
            st.pending = None;
        }

        let (bucket, snapped_sec) = compute_preview_bucket(time_sec, duration_sec);

        if let Some(entry) = self.frame_cache.get_mut(&bucket) {
            self.cache_clock = self.cache_clock.saturating_add(1);
            entry.last_touch = self.cache_clock;
            self.last_requested = Some((self.generation, bucket));

            // Отменяем устаревший отложенный seek, если курсор вернулся на уже закэшированный кадр
            let (lock, _) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.pending = None;
            return Some(entry.frame.clone());
        }

        if self.last_requested == Some((self.generation, bucket)) {
            return None;
        }
        self.last_requested = Some((self.generation, bucket));

        let req = PreviewRequest {
            generation: self.generation,
            path: path.to_path_buf(),
            bucket,
            time_sec: snapped_sec,
            due_at: Instant::now() + Duration::from_millis(PREVIEW_DEBOUNCE_MS),
        };

        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.active_generation = self.generation;
        st.release_player = false;
        st.pending = Some(req);
        cvar.notify_one();
        None
    }

    /// Забирает самый свежий готовый кадр из фонового потока (неблокирующе).
    pub fn poll_ready(&mut self) -> Option<ScrubPreviewFrame> {
        let mut latest: Option<ScrubPreviewFrame> = None;
        while let Ok(ev) = self.ready_rx.try_recv() {
            match ev {
                WorkerEvent::Ready(frame) => {
                    if frame.generation != self.generation {
                        continue;
                    }
                    self.cache_clock = self.cache_clock.saturating_add(1);
                    self.frame_cache.insert(
                        frame.bucket,
                        CachedPreviewFrame {
                            frame: frame.clone(),
                            last_touch: self.cache_clock,
                        },
                    );
                    evict_frame_cache(&mut self.frame_cache, PREVIEW_FRAME_CACHE_LIMIT);
                    latest = Some(frame);
                }
                WorkerEvent::Failed { generation, bucket } => {
                    if self.last_requested == Some((generation, bucket)) {
                        self.last_requested = None;
                    }
                }
            }
        }
        latest
    }

    /// Сбрасывает текущий контекст и освобождает фоновый инстанс `libmpv`
    /// (вызывать при уходе с видео, переключении на аудио/веб или Stop).
    pub fn clear(&mut self) {
        self.active_path = None;
        self.last_requested = None;
        self.frame_cache.clear();
        self.generation = self.generation.wrapping_add(1).max(1);
        while self.ready_rx.try_recv().is_ok() {}

        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.active_generation = self.generation;
        st.pending = None;
        st.release_player = true;
        cvar.notify_one();
    }

    /// Полная остановка воркера и выгрузка `libmpv` перед выходом приложения.
    pub fn shutdown(&mut self) {
        self.active_path = None;
        self.last_requested = None;
        self.frame_cache.clear();
        {
            let (lock, cvar) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.pending = None;
            st.release_player = true;
            st.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        while self.ready_rx.try_recv().is_ok() {}
    }
}

impl Default for ScrubPreviewEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ScrubPreviewEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn compute_preview_bucket(time_sec: f64, duration_sec: f64) -> (u64, f64) {
    if !time_sec.is_finite() || !duration_sec.is_finite() || duration_sec <= 0.0 {
        return (0, 0.0);
    }
    let max_seek = (duration_sec - 0.25).max(0.0);
    let clamped = time_sec.clamp(0.0, max_seek);
    let step = if duration_sec <= 600.0 {
        1.0
    } else if duration_sec <= 2400.0 {
        2.0
    } else {
        3.0
    };
    let bucket = (clamped / step).round().max(0.0) as u64;
    let snapped = (bucket as f64 * step).clamp(0.0, max_seek);
    (bucket, snapped)
}

pub fn fit_preview_dimensions(aspect: f64, max_w: u32, max_h: u32) -> (u32, u32) {
    let safe_aspect = if aspect.is_finite() && aspect > 0.1 {
        aspect.clamp(0.45, 2.6)
    } else {
        16.0 / 9.0
    };

    let mw = max_w.max(64) as f64;
    let mh = max_h.max(64) as f64;

    let (raw_w, raw_h) = if safe_aspect >= mw / mh {
        (mw, mw / safe_aspect)
    } else {
        (mh * safe_aspect, mh)
    };

    let w = ((raw_w.round() as u32).clamp(64, max_w.max(64))) & !1;
    let h = ((raw_h.round() as u32).clamp(64, max_h.max(64))) & !1;
    (w.max(64), h.max(64))
}

fn evict_frame_cache(cache: &mut HashMap<u64, CachedPreviewFrame>, limit: usize) {
    while cache.len() > limit {
        let oldest = cache
            .iter()
            .min_by_key(|(_, v)| v.last_touch)
            .map(|(&k, _)| k);
        if let Some(key) = oldest {
            cache.remove(&key);
        } else {
            break;
        }
    }
}

struct BgPreviewPlayer {
    mpv: MpvInstance,
    frame_ready: Arc<AtomicBool>,
    loaded_path: Option<PathBuf>,
}

impl BgPreviewPlayer {
    fn create(dll_path: &Path) -> Option<Self> {
        let required = [
            ("vo", "libmpv"),
            ("ao", "null"),
            ("aid", "no"),
            ("sid", "no"),
            ("keep-open", "yes"),
            ("pause", "yes"),
            ("audio-display", "no"),
            ("hr-seek", "no"),
            ("hwdec", "no"),
        ];
        let optional = [
            ("osc", "no"),
            ("osd-level", "0"),
            ("config", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("terminal", "no"),
            ("msg-level", "all=no"),
            ("cache", "no"),
            ("demuxer-readahead-secs", "1"),
            ("vd-lavc-fast", "yes"),
            ("vd-lavc-skiploopfilter", "nonkey"),
            ("vd-lavc-threads", "2"),
            ("sws-scaler", "fast-bilinear"),
        ];

        let mut mpv = match MpvInstance::new_with_soft_options(dll_path, &required, &optional) {
            Ok(m) => m,
            Err(err) => {
                warn!("scrub-preview: failed to create background libmpv: {err}");
                return None;
            }
        };

        let frame_ready = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&frame_ready);
        if let Err(err) = mpv.init_sw_render(move || {
            flag.store(true, Ordering::Release);
        }) {
            warn!("scrub-preview: failed to create SW render context: {err}");
            return None;
        }

        Some(Self {
            mpv,
            frame_ready,
            loaded_path: None,
        })
    }

    fn is_superseded(shared: &(Mutex<WorkerShared>, Condvar), req: &PreviewRequest) -> bool {
        let st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown || st.release_player || st.active_generation != req.generation {
            return true;
        }
        st.pending
            .as_ref()
            .map(|p| p.bucket != req.bucket || p.generation != req.generation)
            .unwrap_or(false)
    }

    fn capture_frame(
        &mut self,
        req: &PreviewRequest,
        shared: &(Mutex<WorkerShared>, Condvar),
    ) -> Option<ScrubPreviewFrame> {
        let same_file = self.loaded_path.as_deref() == Some(req.path.as_path());
        self.frame_ready.store(false, Ordering::Release);
        let _ = self.mpv.poll_render_update();

        if !same_file {
            self.loaded_path = None;
            let _ = self
                .mpv
                .set_property_string("start", &format!("+{:.3}", req.time_sec));
            let path_str = req.path.to_string_lossy();
            if let Err(err) = self.mpv.command(&["loadfile", &path_str, "replace"]) {
                debug!("scrub-preview: loadfile error: {err}");
                return None;
            }
            let _ = self.mpv.set_property_flag("pause", true);

            let deadline = Instant::now() + Duration::from_millis(LOAD_WAIT_MS);
            let mut file_loaded = false;
            let mut got_frame = false;

            while Instant::now() < deadline {
                if Self::is_superseded(shared, req) {
                    return None;
                }
                let ev = self.mpv.wait_event_id(0.015);
                match ev {
                    MPV_EVENT_SHUTDOWN | MPV_EVENT_END_FILE => {
                        self.loaded_path = None;
                        return None;
                    }
                    MPV_EVENT_FILE_LOADED | MPV_EVENT_PLAYBACK_RESTART => {
                        file_loaded = true;
                    }
                    _ => {}
                }
                if self.frame_ready.load(Ordering::Acquire) {
                    if (self.mpv.poll_render_update() & MPV_RENDER_UPDATE_FRAME) != 0 {
                        got_frame = true;
                        break;
                    }
                } else if file_loaded
                    && (self.mpv.poll_render_update() & MPV_RENDER_UPDATE_FRAME) != 0
                {
                    got_frame = true;
                    break;
                }
            }

            if !file_loaded && !got_frame {
                return None;
            }
            self.loaded_path = Some(req.path.clone());
        } else {
            let target = format!("{:.3}", req.time_sec);
            if self
                .mpv
                .command(&["seek", &target, "absolute+keyframes"])
                .is_err()
            {
                let _ = self.mpv.command(&["seek", &target, "absolute"]);
            }

            let deadline = Instant::now() + Duration::from_millis(SEEK_WAIT_MS);
            let mut restarted = false;

            while Instant::now() < deadline {
                if Self::is_superseded(shared, req) {
                    return None;
                }
                let ev = self.mpv.wait_event_id(0.012);
                match ev {
                    MPV_EVENT_SHUTDOWN | MPV_EVENT_END_FILE => {
                        self.loaded_path = None;
                        return None;
                    }
                    MPV_EVENT_PLAYBACK_RESTART => {
                        restarted = true;
                    }
                    MPV_EVENT_NONE => {}
                    _ => {}
                }
                if self.frame_ready.load(Ordering::Acquire) {
                    let flags = self.mpv.poll_render_update();
                    if (flags & MPV_RENDER_UPDATE_FRAME) != 0 {
                        break;
                    }
                }
                if restarted {
                    let _ = self.mpv.poll_render_update();
                    break;
                }
            }
        }

        if Self::is_superseded(shared, req) {
            return None;
        }

        let aspect = self
            .mpv
            .get_property_double("video-params/aspect")
            .filter(|a| a.is_finite() && *a > 0.1)
            .or_else(|| {
                let w = self
                    .mpv
                    .get_property_i64("video-params/dw")
                    .or_else(|| self.mpv.get_property_i64("video-params/w"))?;
                let h = self
                    .mpv
                    .get_property_i64("video-params/dh")
                    .or_else(|| self.mpv.get_property_i64("video-params/h"))?;
                if w > 0 && h > 0 {
                    Some(w as f64 / h as f64)
                } else {
                    None
                }
            })
            .unwrap_or(16.0 / 9.0);

        let (w, h) = fit_preview_dimensions(aspect, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        if let Err(err) = self.mpv.render_sw(&mut rgba, w as i32, h as i32) {
            debug!("scrub-preview: render_sw error: {err}");
            return None;
        }

        // Гарантируем непрозрачность кадра для OpenGL/femtovg
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }

        Some(ScrubPreviewFrame {
            generation: req.generation,
            bucket: req.bucket,
            time_sec: req.time_sec,
            width: w,
            height: h,
            rgba,
        })
    }
}

fn run_preview_worker(
    dll_path: PathBuf,
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    ready_tx: Sender<WorkerEvent>,
) {
    let mut player: Option<BgPreviewPlayer> = None;

    loop {
        let req = {
            let (lock, cvar) = &*shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.shutdown {
                    drop(player);
                    return;
                }
                if st.release_player {
                    st.release_player = false;
                    drop(player.take());
                }
                if let Some(ref pending) = st.pending {
                    let now = Instant::now();
                    if now >= pending.due_at {
                        break st.pending.take();
                    }
                    let wait = pending.due_at.saturating_duration_since(now);
                    let (guard, _) = cvar
                        .wait_timeout(st, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                } else if player.is_some() {
                    let (guard, res) = cvar
                        .wait_timeout(st, Duration::from_secs(IDLE_RELEASE_SECS))
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                    if res.timed_out() && st.pending.is_none() {
                        drop(player.take());
                    }
                } else {
                    st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            }
        };

        let Some(req) = req else {
            continue;
        };
        if !req.path.is_file() {
            let _ = ready_tx.send(WorkerEvent::Failed {
                generation: req.generation,
                bucket: req.bucket,
            });
            continue;
        }

        if player.is_none() {
            player = BgPreviewPlayer::create(&dll_path);
        }
        let Some(bg) = player.as_mut() else {
            let _ = ready_tx.send(WorkerEvent::Failed {
                generation: req.generation,
                bucket: req.bucket,
            });
            continue;
        };

        match bg.capture_frame(&req, &shared) {
            Some(frame) => {
                if ready_tx.send(WorkerEvent::Ready(frame)).is_err() {
                    break;
                }
            }
            None => {
                if ready_tx
                    .send(WorkerEvent::Failed {
                        generation: req.generation,
                        bucket: req.bucket,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_dimensions_preserve_aspect_and_even_alignment() {
        let (w16, h16) = fit_preview_dimensions(16.0 / 9.0, 280, 176);
        assert_eq!(w16, 280);
        assert_eq!(h16, 158);
        assert_eq!(w16 % 2, 0);
        assert_eq!(h16 % 2, 0);

        let (w43, h43) = fit_preview_dimensions(4.0 / 3.0, 280, 176);
        assert_eq!(h43, 176);
        assert!((232..=236).contains(&w43));
        assert_eq!(w43 % 2, 0);

        let (wv, hv) = fit_preview_dimensions(9.0 / 16.0, 280, 176);
        assert_eq!(hv, 176);
        assert!((96..=100).contains(&wv));
        assert_eq!(wv % 2, 0);
    }

    #[test]
    fn preview_bucket_clamps_end_and_scales_with_duration() {
        let (b0, t0) = compute_preview_bucket(-5.0, 300.0);
        assert_eq!((b0, t0), (0, 0.0));

        let (b_end, t_end) = compute_preview_bucket(300.0, 300.0);
        assert!(t_end < 300.0);
        assert!(b_end > 0);

        let (b_a, _) = compute_preview_bucket(120.4, 1800.0);
        let (b_b, _) = compute_preview_bucket(120.8, 1800.0);
        assert_eq!(b_a, b_b);
    }

    #[test]
    fn frame_cache_evicts_oldest_entries() {
        let mut cache = HashMap::new();
        for i in 0..5u64 {
            cache.insert(
                i,
                CachedPreviewFrame {
                    frame: ScrubPreviewFrame {
                        generation: 1,
                        bucket: i,
                        time_sec: i as f64,
                        width: 4,
                        height: 4,
                        rgba: Vec::new(),
                    },
                    last_touch: i + 1,
                },
            );
        }
        evict_frame_cache(&mut cache, 3);
        assert_eq!(cache.len(), 3);
        assert!(!cache.contains_key(&0));
        assert!(!cache.contains_key(&1));
        assert!(cache.contains_key(&2));
        assert!(cache.contains_key(&4));
    }
}
