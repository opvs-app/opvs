mod audio_dsp;
mod mpv_ffi;
mod preview;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
pub use audio_dsp::{
    build_full_audio_filter_graph, build_swresample_opts, compute_eq_auto_preamp_db,
    db_to_linear_gain, eq_band_label, format_bits_hint, format_eq_gain, has_active_eq_bands,
    AudioPathSnapshot, EQ_BAND_COUNT, EQ_BAND_FREQS, EQ_PREAMP_LABEL,
};
pub use mpv_ffi::MpvInstance;
pub use preview::{ScrubPreviewEngine, ScrubPreviewFrame};
use tracing::{info, warn};

const PENDING_SEEK_HOLD_MS: u64 = 450;
const PENDING_RESUME_HOLD_MS: u64 = 2000;
const PENDING_SEEK_SETTLE_SEC: f64 = 0.35;

#[derive(Debug, Clone)]
pub struct PlayerState {
    pub playing: bool,
    pub title: String,
    pub volume: f32,
    pub muted: bool,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            playing: false,
            title: "OPVS".into(),
            volume: 80.0,
            muted: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PlaybackMetrics {
    pub position: f64,
    pub duration: f64,
    pub demuxer_cache_duration: f64,
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    pub current_chapter: i64,
    pub file_loaded: bool,
    pub eof_reached: bool,
    pub intended_playing: bool,
    pub load_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTrack {
    pub id: i64,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaChapter {
    pub index: i64,
    pub title: String,
    pub start_sec: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaQuality {
    pub badge: String,
    pub line1: String,
    pub line2: String,
    pub is_hires: bool,
}

fn format_track_label(
    id: i64,
    lang: Option<String>,
    title: Option<String>,
    codec: Option<String>,
) -> String {
    let mut parts = Vec::new();
    if let Some(l) = lang.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("[{l}]"));
    }
    if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
        parts.push(t);
    } else {
        parts.push(format!("#{id}"));
    }
    if let Some(c) = codec.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("({c})"));
    }
    parts.join(" ")
}

pub fn is_opening_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| {
            matches!(
                w,
                "op" | "op1" | "op2" | "opening" | "intro" | "опенинг" | "интро" | "заставка"
            )
        })
}

fn sanitize_eq_band(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(-12.0, 12.0)
    } else {
        0.0
    }
}

fn normalize_autoeq_input(
    name: Option<String>,
    preamp_db: f32,
    lavfi_filters: Vec<String>,
) -> (Option<String>, f32, Vec<String>) {
    let active_name = name.filter(|s| !s.trim().is_empty());
    let clean_filters: Vec<String> = lavfi_filters
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if active_name.is_none() || clean_filters.is_empty() {
        (None, 0.0, Vec::new())
    } else {
        let preamp = if preamp_db.is_finite() {
            preamp_db.clamp(-24.0, 0.0)
        } else {
            0.0
        };
        (active_name, preamp, clean_filters)
    }
}

fn apply_standard_playback_options(mpv: &MpvInstance) {
    let _ = mpv.set_property_string("cache", "auto");
    let _ = mpv.set_property_string("cache-pause", "yes");
    let _ = mpv.set_property_string("demuxer-readahead-secs", "20");
    let _ = mpv.set_property_string("demuxer-lavf-probesize", "5000000");
    let _ = mpv.set_property_string("demuxer-lavf-analyzeduration", "0");
    let _ = mpv.set_property_string("demuxer-lavf-o", "");
    let _ = mpv.set_property_string("speed", "1.0");
    let _ = mpv.set_property_string("ab-loop-a", "no");
    let _ = mpv.set_property_string("ab-loop-b", "no");
}

fn is_still_album_art(video_codec: &str, fps: f64) -> bool {
    let lower = video_codec.to_ascii_lowercase();
    lower.contains("mjpeg")
        || lower.contains("png")
        || lower.contains("webp")
        || lower.contains("bmp")
        || fps <= 1.0
}

fn is_lossless_audio_codec(codec: &str) -> bool {
    let up = codec.trim().to_ascii_uppercase();
    matches!(
        up.as_str(),
        "FLAC"
            | "ALAC"
            | "WAV"
            | "PCM"
            | "AIFF"
            | "APE"
            | "WV"
            | "WAVPACK"
            | "DSD"
            | "DSF"
            | "DFF"
            | "TTA"
    ) || up.starts_with("PCM_")
        || up.starts_with("DSD_")
}

fn infer_lossless_bit_depth(codec: &str, a_fmt: &str) -> Option<u8> {
    let up = codec.trim().to_ascii_uppercase();
    if up.contains("32") {
        return Some(32);
    }
    if up.contains("24") {
        return Some(24);
    }
    if up.contains("16") {
        return Some(16);
    }
    let fmt = a_fmt.trim().to_ascii_lowercase();
    if fmt.contains("24") {
        Some(24)
    } else if fmt.contains("32") {
        // libmpv распаковывает 24-bit lossless (FLAC/ALAC) в s32
        Some(24)
    } else if fmt.contains("16") {
        Some(16)
    } else if fmt.contains("float") || fmt.contains("double") {
        Some(32)
    } else {
        None
    }
}

fn resolve_source_bits_hint(codec: &str, mpv_format: &str) -> Option<u8> {
    if is_lossless_audio_codec(codec) {
        infer_lossless_bit_depth(codec, mpv_format).or_else(|| format_bits_hint(mpv_format))
    } else {
        None
    }
}

fn classify_audio_quality(a_codec: &str, rate: u32, ch_count: i64, a_fmt: &str) -> MediaQuality {
    let codec_up = a_codec.trim().to_ascii_uppercase();
    let lossless = is_lossless_audio_codec(&codec_up);
    let bits_opt = if lossless {
        infer_lossless_bit_depth(&codec_up, a_fmt)
    } else {
        None
    };

    let khz = (rate as f64) / 1000.0;
    let khz_str = if (khz - khz.round()).abs() < 0.05 {
        format!("{:.0} kHz", khz.round())
    } else {
        format!("{khz:.1} kHz")
    };

    let is_hires = lossless && (rate > 48_000 || bits_opt.unwrap_or(0) >= 24);
    let badge = if is_hires {
        "Hi-Res".to_string()
    } else if !codec_up.is_empty() {
        codec_up.clone()
    } else {
        "AUDIO".to_string()
    };

    let ch_str = match ch_count {
        1 => "Mono".to_string(),
        2 | 0 => "Stereo".to_string(),
        n => format!("{n}ch"),
    };

    let line1 = match bits_opt {
        Some(bits) => format!("{bits}-bit · {khz_str}"),
        None => khz_str,
    };
    let line2 = if codec_up.is_empty() {
        ch_str
    } else {
        format!("{codec_up} · {ch_str}")
    };

    MediaQuality {
        badge,
        line1,
        line2,
        is_hires,
    }
}

fn resolve_reported_position(mpv_pos: f64, pending: Option<(f64, bool)>) -> (f64, bool) {
    if let Some((target, expired)) = pending {
        let settled = (mpv_pos - target).abs() <= PENDING_SEEK_SETTLE_SEC || expired;
        if settled {
            (mpv_pos, true)
        } else {
            (target, false)
        }
    } else {
        (mpv_pos, false)
    }
}

fn video_eq_delta(
    prev: (i32, i32, i32, i32),
    next: (i32, i32, i32, i32),
) -> [Option<(&'static str, i32)>; 4] {
    [
        (next.0 != prev.0).then_some(("brightness", next.0)),
        (next.1 != prev.1).then_some(("contrast", next.1)),
        (next.2 != prev.2).then_some(("gamma", next.2)),
        (next.3 != prev.3).then_some(("saturation", next.3)),
    ]
}

fn resolve_live_audio_device<'a>(
    requested: &'a str,
    available: &[(String, String)],
) -> (&'a str, bool) {
    let dev = requested.trim();
    if dev.is_empty() || dev == "auto" {
        return ("auto", false);
    }
    if available.iter().any(|(id, _)| id == dev) {
        (dev, false)
    } else {
        ("auto", true)
    }
}

pub struct PlayerEngine {
    dll_path: Option<PathBuf>,
    video_wid: Option<isize>,
    mpv: RefCell<Option<MpvInstance>>,
    state: PlayerState,
    backend_info: String,
    // Сохранённые настройки Hi-Fi / DSP / видео / субтитров (переживают ленивый старт и unload_mpv)
    soxr_enabled: Cell<bool>,
    audio_dither: Cell<bool>,
    wasapi_exclusive: Cell<bool>,
    gapless_audio: Cell<bool>,
    replaygain_mode: RefCell<String>,
    audio_device: RefCell<String>,
    loop_file: Cell<bool>,
    eq_bands: [f32; EQ_BAND_COUNT],
    eq_auto_preamp: bool,
    eq_bypass: bool,
    autoeq_name: Option<String>,
    autoeq_preamp_db: f32,
    autoeq_filters: Vec<String>,
    audio_norm: bool,
    applied_af_graph: RefCell<String>,
    eq_nodes_mounted: Cell<bool>,
    eq_preamp_mounted: Cell<bool>,
    af_dirty: Cell<bool>,
    cached_audio_devices: RwLock<Vec<(String, String)>>,
    pending_seek: Cell<Option<(f64, Instant)>>,
    intended_playing: Cell<bool>,
    video_eq_cache: Cell<(i32, i32, i32, i32)>,
    video_aspect: RefCell<String>,
    video_zoom_cache: Cell<f64>,
    hdr_mode: RefCell<String>,
    sub_visible: Cell<bool>,
    sub_style_cache: Cell<Option<(f64, i32, i32, f64)>>,
    sub_appearance_cache: Cell<Option<(i32, i32)>>,
}

fn read_audio_devices_from_mpv(mpv: &MpvInstance) -> Vec<(String, String)> {
    let count = mpv
        .get_property_i64("audio-device-list/count")
        .unwrap_or(0)
        .max(0);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Some(name) = mpv.get_property_string(&format!("audio-device-list/{i}/name")) else {
            continue;
        };
        let desc = mpv
            .get_property_string(&format!("audio-device-list/{i}/description"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| name.clone());
        out.push((name, desc));
    }
    if out.is_empty() {
        out.push(("auto".into(), "Auto".into()));
    }
    out
}

fn find_libmpv_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [
                dir.join("assets").join("libmpv-2.dll"),
                dir.join("libmpv-2.dll"),
                dir.join("..")
                    .join("..")
                    .join("assets")
                    .join("libmpv-2.dll"),
            ] {
                if cand.exists() {
                    paths.push(cand);
                }
            }
        }
    }
    for rel in [
        "assets/libmpv-2.dll",
        "../assets/libmpv-2.dll",
        "../../assets/libmpv-2.dll",
    ] {
        let p = PathBuf::from(rel);
        if p.exists() {
            paths.push(p);
        }
    }
    paths.push(PathBuf::from("libmpv-2.dll"));
    paths
}

/// Возвращает путь к найденной `libmpv-2.dll` на диске (для фоновых модулей вроде `mod-p2p-stream`).
pub fn find_libmpv_dll() -> Option<PathBuf> {
    find_libmpv_candidates().into_iter().find(|p| p.exists())
}

impl PlayerEngine {
    pub fn new() -> Self {
        Self::new_with_wid(None)
    }

    /// Создаёт `PlayerEngine` в ленивом режиме: на старте только находит `libmpv-2.dll`,
    /// а тяжёлый `MpvInstance` (D3D11 `vo=gpu-next` + `libplacebo`) поднимает по первому запросу.
    pub fn new_with_wid(video_wid: Option<isize>) -> Self {
        let valid_wid = video_wid.filter(|w| *w != 0);
        let dll_path = find_libmpv_dll();

        let (title, backend_info) = if let Some(ref dll) = dll_path {
            info!(
                dll = %dll.display(),
                wid = ?valid_wid,
                "libmpv standby (lazy init on first media playback)"
            );
            let info = if valid_wid.is_some() {
                "libmpv (D3D11 gpu-next)".to_string()
            } else {
                "libmpv (headless)".to_string()
            };
            ("OPVS".to_string(), info)
        } else {
            warn!("libmpv-2.dll not found in assets/");
            (
                "Не найдена assets/libmpv-2.dll — положи DLL и перезапусти OPVS".to_string(),
                "libmpv: нет DLL".to_string(),
            )
        };

        Self {
            dll_path,
            video_wid: valid_wid,
            mpv: RefCell::new(None),
            state: PlayerState {
                title,
                ..PlayerState::default()
            },
            backend_info,
            soxr_enabled: Cell::new(true),
            audio_dither: Cell::new(true),
            wasapi_exclusive: Cell::new(false),
            gapless_audio: Cell::new(true),
            replaygain_mode: RefCell::new("no".into()),
            audio_device: RefCell::new("auto".into()),
            loop_file: Cell::new(false),
            eq_bands: [0.0; EQ_BAND_COUNT],
            eq_auto_preamp: false,
            eq_bypass: false,
            autoeq_name: None,
            autoeq_preamp_db: 0.0,
            autoeq_filters: Vec::new(),
            audio_norm: false,
            applied_af_graph: RefCell::new(String::new()),
            eq_nodes_mounted: Cell::new(false),
            eq_preamp_mounted: Cell::new(false),
            af_dirty: Cell::new(false),
            cached_audio_devices: RwLock::new(vec![("auto".into(), "Auto".into())]),
            pending_seek: Cell::new(None),
            intended_playing: Cell::new(false),
            video_eq_cache: Cell::new((0, 0, 0, 0)),
            video_aspect: RefCell::new("auto".into()),
            video_zoom_cache: Cell::new(0.0),
            hdr_mode: RefCell::new("auto".into()),
            sub_visible: Cell::new(true),
            sub_style_cache: Cell::new(None),
            sub_appearance_cache: Cell::new(None),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.dll_path.is_some()
    }

    pub fn is_loaded(&self) -> bool {
        self.mpv.borrow().is_some()
    }

    pub fn backend_info(&self) -> &str {
        &self.backend_info
    }

    fn mpv_unavailable_err(&self) -> anyhow::Error {
        if self.dll_path.is_some() {
            anyhow::anyhow!("Воспроизведение не активно (libmpv в режиме ожидания)")
        } else {
            anyhow::anyhow!("libmpv-2.dll не загружена")
        }
    }

    /// Лениво инициализирует `MpvInstance` и восстанавливает все сохранённые настройки Hi-Fi/EQ/видео.
    fn ensure_mpv(&self) -> Result<()> {
        if self.mpv.borrow().is_some() {
            return Ok(());
        }
        let Some(dll) = self.dll_path.as_ref() else {
            bail!("libmpv-2.dll не загружена");
        };

        let mpv = MpvInstance::new(dll, self.video_wid)?;
        let (maj, min) = mpv.api_version();
        let ver = mpv
            .mpv_version()
            .unwrap_or_else(|| format!("API {maj}.{min}"));
        info!(
            dll = %dll.display(),
            version = %ver,
            wid = ?self.video_wid,
            "libmpv instance initialized"
        );

        let _ = mpv.set_property_string("volume-max", "130");
        let _ = mpv.set_property_double("volume", (self.state.volume as f64).clamp(0.0, 130.0));
        let _ = mpv.set_property_flag("mute", self.state.muted);
        let _ = mpv.set_property_string("replaygain-clip", "no");
        let _ = mpv.set_property_string(
            "gapless-audio",
            if self.gapless_audio.get() {
                "yes"
            } else {
                "no"
            },
        );
        let _ = mpv.set_property_string("replaygain", self.replaygain_mode.borrow().as_str());
        let excl = self.wasapi_exclusive.get();
        let _ = mpv.set_property_double("audio-wait-open", if excl { 0.2 } else { 0.0 });
        let _ = mpv.set_property_string("audio-exclusive", if excl { "yes" } else { "no" });

        let swr = build_swresample_opts(self.soxr_enabled.get(), self.audio_dither.get());
        if let Err(err) = mpv.set_property_string("audio-swresample-o", &swr) {
            warn!(error = %err, "libmpv rejected audio-swresample-o (SoXR)");
        }

        let live_devices = read_audio_devices_from_mpv(&mpv);
        if let Ok(mut cache) = self.cached_audio_devices.write() {
            *cache = live_devices.clone();
        }
        let wanted_dev = self.audio_device.borrow().clone();
        let (candidate, fell_back) = resolve_live_audio_device(&wanted_dev, &live_devices);
        if fell_back {
            warn!(
                device = %wanted_dev.trim(),
                "Saved audio output device not found in live WASAPI list, falling back to auto"
            );
            *self.audio_device.borrow_mut() = "auto".into();
        } else if candidate != "auto" {
            if let Err(err) = mpv.set_property_string("audio-device", candidate) {
                warn!(
                    device = %candidate,
                    error = %err,
                    "Failed to select saved audio output device, falling back to auto"
                );
                *self.audio_device.borrow_mut() = "auto".into();
            }
        }

        if self.loop_file.get() {
            let _ = mpv.set_property_string("loop-file", "inf");
        }

        let (b, c, g, s) = self.video_eq_cache.get();
        if (b, c, g, s) != (0, 0, 0, 0) {
            let _ = mpv.set_property_string("brightness", &b.to_string());
            let _ = mpv.set_property_string("contrast", &c.to_string());
            let _ = mpv.set_property_string("gamma", &g.to_string());
            let _ = mpv.set_property_string("saturation", &s.to_string());
        }
        let aspect = self.video_aspect.borrow().clone();
        if aspect != "auto" {
            let _ = mpv.set_property_string("video-aspect-override", &aspect);
        }
        let zoom = self.video_zoom_cache.get();
        if zoom.abs() >= 1e-4 {
            let _ = mpv.set_property_string("video-zoom", &format!("{zoom:.3}"));
        }
        let hdr = self.hdr_mode.borrow().clone();
        if hdr != "auto" {
            let _ = mpv.set_property_string("tone-mapping", &hdr);
        }
        if !self.sub_visible.get() {
            let _ = mpv.set_property_string("sub-visibility", "no");
        }
        if let Some((sc, pos, mx, delay)) = self.sub_style_cache.get() {
            let _ = mpv.set_property_string("sub-scale", &format!("{sc:.3}"));
            let _ = mpv.set_property_string("sub-pos", &pos.to_string());
            let _ = mpv.set_property_string("sub-margin-x", &mx.to_string());
            let _ = mpv.set_property_string("sub-delay", &format!("{delay:.3}"));
        }
        if let Some((out_c, bg_c)) = self.sub_appearance_cache.get() {
            let border_size = (out_c as f64 / 100.0) * 4.5;
            let _ = mpv.set_property_string("sub-border-size", &format!("{border_size:.3}"));
            let _ = mpv.set_property_string("sub-back-color", &format_mpv_sub_back_color(bg_c));
        }

        *self.mpv.borrow_mut() = Some(mpv);
        if let Err(err) = self.apply_audio_filter_graph(true) {
            warn!(error = %err, "Failed to apply audio filter graph on lazy libmpv init");
        }
        Ok(())
    }

    /// Полностью выгружает `MpvInstance` (освобождает D3D11/декодер/буферы),
    /// сохраняя все пользовательские настройки для бесшовного повторного запуска.
    pub fn unload_mpv(&mut self) {
        let had = self.mpv.borrow_mut().take().is_some();
        self.pending_seek.set(None);
        self.state.playing = false;
        self.intended_playing.set(false);
        self.applied_af_graph.borrow_mut().clear();
        self.eq_nodes_mounted.set(false);
        self.eq_preamp_mounted.set(false);
        self.af_dirty.set(false);
        if had {
            info!("libmpv instance unloaded (standby, RAM/VRAM released)");
        }
    }

    pub fn open_file(&mut self, path: &Path) -> Result<String> {
        self.open_file_range(path, None, None)
    }

    pub fn open_file_at(&mut self, path: &Path, start_sec: Option<f64>) -> Result<String> {
        self.open_file_range(path, start_sec, None)
    }

    /// Открывает локальный файл с опциональным диапазоном `[start_sec..end_sec]` (в т.ч. для треков из `.cue`).
    pub fn open_file_range(
        &mut self,
        path: &Path,
        start_sec: Option<f64>,
        end_sec: Option<f64>,
    ) -> Result<String> {
        self.ensure_mpv()?;
        self.sync_audio_filter_graph_if_dirty();
        let start_val = start_sec.filter(|p| p.is_finite() && *p > 0.0);
        let path_str = path.to_string_lossy();
        {
            let guard = self.mpv.borrow();
            let Some(mpv) = guard.as_ref() else {
                bail!("libmpv-2.dll не загружена");
            };
            self.pending_seek.set(None);
            apply_standard_playback_options(mpv);
            let _ = mpv.command(&["change-list", "audio-files", "clr", ""]);

            if let Some(pos) = start_val {
                let _ = mpv.set_property_string("start", &format!("+{pos:.3}"));
                self.pending_seek.set(Some((
                    pos,
                    Instant::now() + Duration::from_millis(PENDING_RESUME_HOLD_MS),
                )));
            } else {
                let _ = mpv.set_property_string("start", "none");
            }

            let min_end = start_val.unwrap_or(0.0);
            if let Some(end) = end_sec.filter(|e| e.is_finite() && *e > min_end + 0.05) {
                let _ = mpv.set_property_string("end", &format!("+{end:.3}"));
            } else {
                let _ = mpv.set_property_string("end", "none");
            }

            mpv.prepare_file_load();
            mpv.command(&["loadfile", &path_str, "replace"])?;
            mpv.set_property_flag("pause", false)?;
        }

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path_str.into_owned());
        self.state.title = name.clone();
        self.state.playing = true;
        self.intended_playing.set(true);
        info!(file = %name, start = ?start_val, end = ?end_sec, "Opened media file in libmpv");
        Ok(name)
    }

    /// Открывает сетевой поток (HLS / прямой URL) в libmpv.
    pub fn open_stream(
        &mut self,
        video_url: &str,
        audio_url: Option<&str>,
        title: &str,
    ) -> Result<()> {
        self.ensure_mpv()?;
        self.sync_audio_filter_graph_if_dirty();
        {
            let guard = self.mpv.borrow();
            let Some(mpv) = guard.as_ref() else {
                bail!("libmpv-2.dll не загружена");
            };
            self.pending_seek.set(None);
            apply_standard_playback_options(mpv);
            let _ = mpv.set_property_string("start", "none");
            let _ = mpv.set_property_string("end", "none");
            let _ = mpv.command(&["change-list", "audio-files", "clr", ""]);
            if let Some(aud) = audio_url.filter(|s| !s.is_empty()) {
                let _ = mpv.command(&["change-list", "audio-files", "append", aud]);
            }
            mpv.prepare_file_load();
            mpv.command(&["loadfile", video_url, "replace"])?;
            mpv.set_property_flag("pause", false)?;
        }

        self.state.title = title.to_string();
        self.state.playing = true;
        self.intended_playing.set(true);
        info!(
            title = %title,
            split_audio = audio_url.is_some(),
            "Opened network stream in libmpv"
        );
        Ok(())
    }

    /// Открывает локальный live P2P-поток с быстрым пробингом и минимальной буферизацией.
    pub fn open_p2p_stream(
        &mut self,
        video_url: &str,
        audio_url: Option<&str>,
        title: &str,
    ) -> Result<()> {
        self.ensure_mpv()?;
        self.sync_audio_filter_graph_if_dirty();
        {
            let guard = self.mpv.borrow();
            let Some(mpv) = guard.as_ref() else {
                bail!("libmpv-2.dll не загружена");
            };
            self.pending_seek.set(None);
            let _ = mpv.set_property_string("cache", "no");
            let _ = mpv.set_property_string("cache-pause", "no");
            let _ = mpv.set_property_string("demuxer-readahead-secs", "0.1");
            let _ = mpv.set_property_string("demuxer-lavf-probesize", "262144");
            let _ = mpv.set_property_string("demuxer-lavf-analyzeduration", "0.3");
            let _ = mpv.set_property_string("demuxer-lavf-o", "fflags=+nobuffer");
            let _ = mpv.set_property_string("speed", "1.0");
            let _ = mpv.set_property_string("ab-loop-a", "no");
            let _ = mpv.set_property_string("ab-loop-b", "no");
            let _ = mpv.set_property_string("start", "none");
            let _ = mpv.set_property_string("end", "none");
            let _ = mpv.command(&["change-list", "audio-files", "clr", ""]);
            if let Some(aud) = audio_url.filter(|s| !s.is_empty()) {
                let _ = mpv.command(&["change-list", "audio-files", "append", aud]);
            }
            mpv.prepare_file_load();
            mpv.command(&["loadfile", video_url, "replace"])?;
            mpv.set_property_flag("pause", false)?;
        }

        self.state.title = title.to_string();
        self.state.playing = true;
        self.intended_playing.set(true);
        info!(
            title = %title,
            split_audio = audio_url.is_some(),
            "Opened live P2P stream (low-latency) in libmpv"
        );
        Ok(())
    }

    /// Подменяет внешнюю аудиодорожку на лету (для переключения мульти-озвучки P2P-стрима).
    pub fn replace_external_audio(&self, audio_url: &str) -> Result<()> {
        self.sync_audio_filter_graph_if_dirty();
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        let _ = mpv.command(&["change-list", "audio-files", "clr", ""]);
        mpv.command(&["audio-add", audio_url, "select"])?;
        info!(url = %audio_url, "Reconnected external audio track for P2P stream");
        Ok(())
    }

    pub fn toggle_play(&mut self) -> Result<bool> {
        let next_playing = {
            let guard = self.mpv.borrow();
            let Some(mpv) = guard.as_ref() else {
                return Err(self.mpv_unavailable_err());
            };
            let currently_paused = mpv
                .get_property_flag("pause")
                .unwrap_or(!self.state.playing);
            let next = currently_paused;
            mpv.set_property_flag("pause", !next)?;
            next
        };
        self.state.playing = next_playing;
        self.intended_playing.set(next_playing);
        info!(
            playing = self.state.playing,
            "Toggled pause state in libmpv"
        );
        Ok(self.state.playing)
    }

    /// Полная остановка воспроизведения с освобождением декодера и аудиовыхода (в т.ч. WASAPI Exclusive).
    pub fn stop(&mut self) -> Result<()> {
        self.pending_seek.set(None);
        {
            let guard = self.mpv.borrow();
            if let Some(mpv) = guard.as_ref() {
                mpv.prepare_file_load();
                mpv.command(&["stop"])?;
                info!("Playback stopped, audio output released");
            }
        }
        self.state.playing = false;
        self.intended_playing.set(false);
        Ok(())
    }

    pub fn metrics(&self) -> PlaybackMetrics {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return PlaybackMetrics {
                paused: !self.state.playing,
                volume: self.state.volume as f64,
                muted: self.state.muted,
                current_chapter: -1,
                intended_playing: self.intended_playing.get(),
                ..PlaybackMetrics::default()
            };
        };

        mpv.drain_events();

        let raw_pos = mpv.get_property_double("time-pos").unwrap_or(0.0).max(0.0);
        let now = Instant::now();
        let pending = self.pending_seek.get().map(|(t, until)| (t, now >= until));
        let (position, clear_pending) = resolve_reported_position(raw_pos, pending);
        if clear_pending {
            self.pending_seek.set(None);
        }

        let file_loaded = mpv.is_file_loaded();
        let eof_reached = file_loaded
            && self.pending_seek.get().is_none()
            && mpv.get_property_flag("eof-reached").unwrap_or(false);

        PlaybackMetrics {
            position,
            duration: mpv.get_property_double("duration").unwrap_or(0.0).max(0.0),
            demuxer_cache_duration: mpv
                .get_property_double("demuxer-cache-duration")
                .unwrap_or(0.0)
                .max(0.0),
            paused: mpv
                .get_property_flag("pause")
                .unwrap_or(!self.state.playing),
            volume: mpv
                .get_property_double("volume")
                .unwrap_or(self.state.volume as f64),
            muted: mpv.get_property_flag("mute").unwrap_or(self.state.muted),
            current_chapter: mpv.get_property_i64("chapter").unwrap_or(-1),
            file_loaded,
            eof_reached,
            intended_playing: self.intended_playing.get(),
            load_epoch: mpv.load_epoch(),
        }
    }

    pub fn seek_absolute(&self, seconds: f64) -> Result<()> {
        if !seconds.is_finite() {
            return Ok(());
        }
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        let target = seconds.max(0.0);
        self.pending_seek.set(Some((
            target,
            Instant::now() + Duration::from_millis(PENDING_SEEK_HOLD_MS),
        )));
        mpv.command_async(&["seek", &format!("{target:.3}"), "absolute"])?;
        Ok(())
    }

    pub fn seek_relative(&self, delta: f64) -> Result<()> {
        if !delta.is_finite() {
            return Ok(());
        }
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        self.pending_seek.set(None);
        mpv.command_async(&["seek", &format!("{delta:.3}"), "relative"])?;
        Ok(())
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<f64> {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 130.0)
        } else {
            (self.state.volume as f64).clamp(0.0, 130.0)
        };
        self.state.volume = clamped as f32;
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.set_property_double("volume", clamped)?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(clamped)
    }

    pub fn set_loop_file(&self, enabled: bool) -> Result<bool> {
        self.loop_file.set(enabled);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.set_property_string("loop-file", if enabled { "inf" } else { "no" })?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(enabled)
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        self.state.playing = !paused;
        self.intended_playing.set(!paused);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.set_property_string("pause", if paused { "yes" } else { "no" })?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_speed(&self, speed: f64) -> Result<()> {
        if !speed.is_finite() {
            return Ok(());
        }
        let clamped = speed.clamp(0.25, 4.0);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            let _ = mpv.set_property_string("audio-pitch-correction", "yes");
            mpv.set_property_string("speed", &format!("{clamped:.3}"))?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    fn apply_audio_filter_graph(&self, force: bool) -> Result<()> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            if self.dll_path.is_none() {
                bail!("libmpv-2.dll не загружена");
            }
            return Ok(());
        };
        let af = build_full_audio_filter_graph(
            &self.eq_bands,
            self.eq_auto_preamp,
            self.eq_bypass,
            self.autoeq_preamp_db,
            &self.autoeq_filters,
            self.audio_norm,
        );
        if !force && !self.af_dirty.get() && *self.applied_af_graph.borrow() == af {
            return Ok(());
        }
        mpv.set_property_string("af", &af)?;
        *self.applied_af_graph.borrow_mut() = af.clone();
        let mounted = !self.eq_bypass && has_active_eq_bands(&self.eq_bands);
        self.eq_nodes_mounted.set(mounted);
        self.eq_preamp_mounted.set(mounted && self.eq_auto_preamp);
        self.af_dirty.set(false);
        info!(af = %af, "Applied audio filter graph");
        Ok(())
    }

    fn sync_audio_filter_graph_if_dirty(&self) {
        if self.af_dirty.get() {
            if let Err(err) = self.apply_audio_filter_graph(true) {
                warn!(error = %err, "Failed to sync pending audio filter graph");
            }
        }
    }

    /// Атомарно применяет весь DSP-профиль (AutoEQ + 15-полосный EQ + преамп/байпас + нормализация)
    /// за одну пересборку графа `lavfi`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_audio_dsp_state(
        &mut self,
        bands_db: &[f32; EQ_BAND_COUNT],
        eq_auto_preamp: bool,
        eq_bypass: bool,
        autoeq_name: Option<String>,
        autoeq_preamp_db: f32,
        autoeq_filters: Vec<String>,
        normalize: bool,
    ) -> Result<()> {
        for (dst, src) in self.eq_bands.iter_mut().zip(bands_db.iter()) {
            *dst = sanitize_eq_band(*src);
        }
        self.eq_auto_preamp = eq_auto_preamp;
        self.eq_bypass = eq_bypass;
        let (name, preamp, filters) =
            normalize_autoeq_input(autoeq_name, autoeq_preamp_db, autoeq_filters);
        self.autoeq_name = name;
        self.autoeq_preamp_db = preamp;
        self.autoeq_filters = filters;
        self.audio_norm = normalize;
        self.apply_audio_filter_graph(false)
    }

    /// Бесщелчковое обновление одной полосы 15-полосного EQ через `af-command`.
    /// На первом уходе из плоского EQ (или без открытого аудиопотока) монтирует граф целиком.
    pub fn set_eq_band_live(&mut self, idx: usize, db: f32) -> Result<()> {
        if idx >= EQ_BAND_COUNT {
            return Ok(());
        }
        let clean = sanitize_eq_band(db);
        let prev = self.eq_bands[idx];
        if (prev - clean).abs() < 0.01 {
            return Ok(());
        }
        let prev_preamp_db = compute_eq_auto_preamp_db(&self.eq_bands);
        self.eq_bands[idx] = clean;

        if self.eq_bypass {
            return Ok(());
        }

        let live_handled = {
            let guard = self.mpv.borrow();
            let Some(mpv) = guard.as_ref() else {
                if self.dll_path.is_none() {
                    bail!("libmpv-2.dll не загружена");
                }
                return Ok(());
            };
            let stream_live = mpv.get_property_i64("audio-params/samplerate").unwrap_or(0) > 0;
            if self.eq_nodes_mounted.get() && stream_live {
                let new_preamp_db = compute_eq_auto_preamp_db(&self.eq_bands);
                let preamp_changed =
                    self.eq_preamp_mounted.get() && (new_preamp_db - prev_preamp_db).abs() >= 0.05;
                let attenuate_first = new_preamp_db < prev_preamp_db;
                let label = eq_band_label(idx);
                let gain_str = format_eq_gain(clean);

                if preamp_changed && attenuate_first {
                    let pre_lin = format!("{:.5}", db_to_linear_gain(new_preamp_db));
                    mpv.command_async(&["af-command", EQ_PREAMP_LABEL, "volume", &pre_lin])?;
                }
                mpv.command_async(&["af-command", &label, "g", &gain_str])?;
                if preamp_changed && !attenuate_first {
                    let pre_lin = format!("{:.5}", db_to_linear_gain(new_preamp_db));
                    mpv.command_async(&["af-command", EQ_PREAMP_LABEL, "volume", &pre_lin])?;
                }
                self.af_dirty.set(true);
                true
            } else {
                false
            }
        };

        if live_handled {
            return Ok(());
        }
        self.apply_audio_filter_graph(false)
    }

    /// Фиксирует завершение перетаскивания ползунка EQ:
    /// если все полосы вернулись в `0.0`, чисто снимает узлы EQ (bit-perfect обход);
    /// иначе оставляет живой граф без щелчка, помечая `af_dirty` до следующего открытия файла/смены тракта.
    pub fn commit_eq_graph(&mut self) -> Result<()> {
        if !self.eq_bypass && self.eq_nodes_mounted.get() && !has_active_eq_bands(&self.eq_bands) {
            return self.apply_audio_filter_graph(false);
        }
        Ok(())
    }

    pub fn set_eq_bands(&mut self, bands_db: &[f32; EQ_BAND_COUNT]) -> Result<()> {
        let mut next = [0.0; EQ_BAND_COUNT];
        for (dst, src) in next.iter_mut().zip(bands_db.iter()) {
            *dst = sanitize_eq_band(*src);
        }
        let prev = self.eq_bands;
        let prev_preamp_db = compute_eq_auto_preamp_db(&prev);
        self.eq_bands = next;

        if self.eq_bypass {
            return Ok(());
        }

        let live_handled = {
            let guard = self.mpv.borrow();
            let Some(mpv) = guard.as_ref() else {
                if self.dll_path.is_none() {
                    bail!("libmpv-2.dll не загружена");
                }
                return Ok(());
            };
            let stream_live = mpv.get_property_i64("audio-params/samplerate").unwrap_or(0) > 0;
            let can_live_update = self.eq_nodes_mounted.get()
                && stream_live
                && has_active_eq_bands(&next)
                && self.eq_preamp_mounted.get() == self.eq_auto_preamp;

            if can_live_update {
                let new_preamp_db = compute_eq_auto_preamp_db(&next);
                let preamp_changed =
                    self.eq_preamp_mounted.get() && (new_preamp_db - prev_preamp_db).abs() >= 0.05;
                let attenuate_first = new_preamp_db < prev_preamp_db;
                let mut changed = false;

                if preamp_changed && attenuate_first {
                    let pre_lin = format!("{:.5}", db_to_linear_gain(new_preamp_db));
                    mpv.command_async(&["af-command", EQ_PREAMP_LABEL, "volume", &pre_lin])?;
                    changed = true;
                }
                for (idx, (old_g, new_g)) in prev.iter().zip(next.iter()).enumerate() {
                    if (old_g - new_g).abs() >= 0.01 {
                        let label = eq_band_label(idx);
                        let gain_str = format_eq_gain(*new_g);
                        mpv.command_async(&["af-command", &label, "g", &gain_str])?;
                        changed = true;
                    }
                }
                if preamp_changed && !attenuate_first {
                    let pre_lin = format!("{:.5}", db_to_linear_gain(new_preamp_db));
                    mpv.command_async(&["af-command", EQ_PREAMP_LABEL, "volume", &pre_lin])?;
                    changed = true;
                }
                if changed {
                    self.af_dirty.set(true);
                }
                true
            } else {
                false
            }
        };

        if live_handled {
            return Ok(());
        }
        self.apply_audio_filter_graph(false)
    }

    pub fn set_eq_auto_preamp(&mut self, enabled: bool) -> Result<()> {
        self.eq_auto_preamp = enabled;
        self.apply_audio_filter_graph(false)
    }

    pub fn set_eq_bypass(&mut self, bypassed: bool) -> Result<()> {
        self.eq_bypass = bypassed;
        self.apply_audio_filter_graph(false)
    }

    pub fn eq_bands(&self) -> [f32; EQ_BAND_COUNT] {
        self.eq_bands
    }

    pub fn set_autoeq_profile(
        &mut self,
        name: Option<String>,
        preamp_db: f32,
        lavfi_filters: Vec<String>,
    ) -> Result<()> {
        let (active_name, preamp, filters) = normalize_autoeq_input(name, preamp_db, lavfi_filters);
        self.autoeq_name = active_name;
        self.autoeq_preamp_db = preamp;
        self.autoeq_filters = filters;
        self.apply_audio_filter_graph(false)?;
        info!(
            autoeq = ?self.autoeq_name,
            bands = self.autoeq_filters.len(),
            preamp = self.autoeq_preamp_db,
            "Updated parametric AutoEQ profile"
        );
        Ok(())
    }

    pub fn clear_autoeq_profile(&mut self) -> Result<()> {
        self.set_autoeq_profile(None, 0.0, Vec::new())
    }

    pub fn set_audio_normalization(&mut self, enabled: bool) -> Result<()> {
        self.audio_norm = enabled;
        self.apply_audio_filter_graph(false)?;
        info!(enabled, "Audio normalization updated (dynaudnorm+alimiter)");
        Ok(())
    }

    pub fn set_soxr_and_dither(&self, soxr_enabled: bool, audio_dither: bool) -> Result<()> {
        self.soxr_enabled.set(soxr_enabled);
        self.audio_dither.set(audio_dither);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            let opts = build_swresample_opts(soxr_enabled, audio_dither);
            mpv.set_property_string("audio-swresample-o", &opts)?;
            info!(
                soxr = soxr_enabled,
                dither = audio_dither,
                "Updated libswresample options"
            );
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_wasapi_exclusive(&self, enabled: bool) -> Result<()> {
        self.wasapi_exclusive.set(enabled);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            // Даём внешнему ЦАП 200мс на переключение частоты в Exclusive, чтобы не щёлкал и не резал старт
            let _ = mpv.set_property_double("audio-wait-open", if enabled { 0.2 } else { 0.0 });
            mpv.set_property_string("audio-exclusive", if enabled { "yes" } else { "no" })?;
            info!(enabled, "WASAPI Exclusive mode updated");
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_replaygain(&self, mode: &str) -> Result<()> {
        let val = match mode {
            "track" | "album" => mode,
            _ => "no",
        };
        *self.replaygain_mode.borrow_mut() = val.to_string();
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            let _ = mpv.set_property_string("replaygain-clip", "no");
            mpv.set_property_string("replaygain", val)?;
            info!(mode = val, "ReplayGain mode updated");
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_gapless_audio(&self, enabled: bool) -> Result<()> {
        self.gapless_audio.set(enabled);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.set_property_string("gapless-audio", if enabled { "yes" } else { "no" })?;
            info!(enabled, "Gapless playback updated");
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn audio_devices(&self) -> Vec<(String, String)> {
        let need_init = self.mpv.borrow().is_none() && self.dll_path.is_some();
        if need_init {
            let _ = self.ensure_mpv();
        }
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return vec![("auto".into(), "Auto".into())];
        };
        let out = read_audio_devices_from_mpv(mpv);
        if let Ok(mut cache) = self.cached_audio_devices.write() {
            *cache = out.clone();
        }
        out
    }

    pub fn current_audio_device(&self) -> String {
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            return mpv
                .get_property_string("audio-device")
                .unwrap_or_else(|| "auto".into());
        }
        self.audio_device.borrow().clone()
    }

    pub fn set_audio_device(&self, name: &str) -> Result<()> {
        let clean = if name.trim().is_empty() {
            "auto"
        } else {
            name.trim()
        };
        *self.audio_device.borrow_mut() = clean.to_string();
        if self.mpv.borrow().is_none() {
            if self.dll_path.is_none() {
                bail!("libmpv-2.dll не загружена");
            }
            return Ok(());
        }
        self.sync_audio_filter_graph_if_dirty();
        let guard = self.mpv.borrow();
        if let Some(mpv) = guard.as_ref() {
            mpv.set_property_string("audio-device", clean)?;
            info!(device = %clean, "Selected audio output device");
        }
        Ok(())
    }

    /// Возвращает `true`, если сейчас воспроизводится аудиофайл (без видеодорожки или только со статичной обложкой).
    pub fn is_audio_only(&self) -> bool {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return false;
        };
        let rate = mpv.get_property_i64("audio-params/samplerate").unwrap_or(0);
        if rate <= 0 {
            return false;
        }
        let v_h = mpv.get_property_i64("video-params/h").unwrap_or(0);
        if v_h <= 0 {
            return true;
        }
        let v_codec = mpv.get_property_string("video-codec").unwrap_or_default();
        let fps = mpv
            .get_property_double("estimated-vf-fps")
            .or_else(|| mpv.get_property_double("container-fps"))
            .unwrap_or(0.0);
        is_still_album_art(&v_codec, fps)
    }

    /// Снимает живой срез реального аудиотракта из `libmpv` для карточки Signal Path.
    pub fn audio_path_snapshot(&self) -> AudioPathSnapshot {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return AudioPathSnapshot::default();
        };

        let source_codec = mpv
            .get_property_string("audio-codec-name")
            .unwrap_or_default()
            .to_ascii_uppercase();
        let source_rate = mpv
            .get_property_i64("audio-params/samplerate")
            .unwrap_or(0)
            .max(0) as u32;
        let source_fmt = mpv
            .get_property_string("audio-params/format")
            .unwrap_or_default();
        let source_bits_hint = resolve_source_bits_hint(&source_codec, &source_fmt);
        let source_channels = mpv
            .get_property_i64("audio-params/channel-count")
            .unwrap_or(0)
            .clamp(0, 32) as u8;

        let output_rate = mpv
            .get_property_i64("audio-out-params/samplerate")
            .unwrap_or(0)
            .max(0) as u32;
        let output_format = mpv
            .get_property_string("audio-out-params/format")
            .unwrap_or_default();
        let current_ao = mpv.get_property_string("current-ao").unwrap_or_default();
        let output_device_id = mpv
            .get_property_string("audio-device")
            .unwrap_or_else(|| "auto".into());
        let output_device_label = self
            .cached_audio_devices
            .read()
            .ok()
            .and_then(|devs| {
                devs.iter()
                    .find(|(id, _)| id == &output_device_id)
                    .map(|(_, desc)| desc.clone())
            })
            .unwrap_or_else(|| output_device_id.clone());

        let wasapi_exclusive = mpv.get_property_flag("audio-exclusive").unwrap_or(false);
        let soxr_enabled = mpv
            .get_property_string("audio-swresample-o")
            .map(|s| s.to_ascii_lowercase().contains("soxr"))
            .unwrap_or(false);
        let replaygain_mode = mpv
            .get_property_string("replaygain")
            .unwrap_or_else(|| "no".into());
        let volume_pct = mpv
            .get_property_double("volume")
            .unwrap_or(self.state.volume as f64) as f32;

        AudioPathSnapshot {
            source_codec,
            source_rate,
            source_bits_hint,
            source_channels,
            output_rate,
            output_format,
            output_device_id,
            output_device_label,
            current_ao,
            wasapi_exclusive,
            soxr_enabled,
            replaygain_mode,
            eq_active: !self.eq_bypass && has_active_eq_bands(&self.eq_bands),
            autoeq_name: if self.eq_bypass {
                None
            } else {
                self.autoeq_name.clone()
            },
            normalization_active: self.audio_norm,
            volume_pct,
        }
    }

    pub fn set_video_eq(
        &self,
        brightness: i32,
        contrast: i32,
        gamma: i32,
        saturation: i32,
    ) -> Result<()> {
        let next = (
            brightness.clamp(-100, 100),
            contrast.clamp(-100, 100),
            gamma.clamp(-100, 100),
            saturation.clamp(-100, 100),
        );
        let prev = self.video_eq_cache.get();
        if next == prev {
            return Ok(());
        }
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.drain_events();
            for (prop, val) in video_eq_delta(prev, next).into_iter().flatten() {
                mpv.command_async(&["set", prop, &val.to_string()])?;
            }
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        self.video_eq_cache.set(next);
        Ok(())
    }

    pub fn set_video_aspect(&self, aspect: &str) -> Result<()> {
        let (store_val, mpv_val) = match aspect {
            "16:9" | "4:3" | "21:9" => (aspect, aspect),
            _ => ("auto", "-1"),
        };
        *self.video_aspect.borrow_mut() = store_val.to_string();
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.drain_events();
            mpv.command_async(&["set", "video-aspect-override", mpv_val])?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_video_zoom(&self, zoom: f64) -> Result<()> {
        let z = if zoom.is_finite() {
            zoom.clamp(-0.5, 1.5)
        } else {
            0.0
        };
        if (z - self.video_zoom_cache.get()).abs() < 1e-4 {
            return Ok(());
        }
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.drain_events();
            mpv.command_async(&["set", "video-zoom", &format!("{z:.3}")])?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        self.video_zoom_cache.set(z);
        Ok(())
    }

    pub fn set_hdr_tone_mapping(&self, mode: &str) -> Result<()> {
        let val = match mode {
            "hable" | "bt.2390" | "clip" | "reinhard" => mode,
            _ => "auto",
        };
        *self.hdr_mode.borrow_mut() = val.to_string();
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.drain_events();
            mpv.command_async(&["set", "tone-mapping", val])?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_sub_visibility(&self, visible: bool) -> Result<()> {
        self.sub_visible.set(visible);
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.set_property_string("sub-visibility", if visible { "yes" } else { "no" })?;
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        Ok(())
    }

    pub fn set_sub_style(&self, scale: f64, pos: i32, margin_x: i32, delay: f64) -> Result<()> {
        let prev = self.sub_style_cache.get();
        let sc = if scale.is_finite() {
            scale.clamp(0.4, 2.5)
        } else {
            prev.map(|(v, _, _, _)| v).unwrap_or(1.0)
        };
        let p = pos.clamp(0, 100);
        let mx = margin_x.clamp(0, 200);
        let d = if delay.is_finite() {
            delay.clamp(-30.0, 30.0)
        } else {
            prev.map(|(_, _, _, v)| v).unwrap_or(0.0)
        };
        let sc_diff = prev
            .map(|(v, _, _, _)| (v - sc).abs() >= 1e-3)
            .unwrap_or(true);
        let p_diff = prev.map(|(_, v, _, _)| v != p).unwrap_or(true);
        let mx_diff = prev.map(|(_, _, v, _)| v != mx).unwrap_or(true);
        let d_diff = prev
            .map(|(_, _, _, v)| (v - d).abs() >= 1e-3)
            .unwrap_or(true);
        if !(sc_diff || p_diff || mx_diff || d_diff) {
            return Ok(());
        }
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.drain_events();
            if sc_diff {
                mpv.command_async(&["set", "sub-scale", &format!("{sc:.3}")])?;
            }
            if p_diff {
                mpv.command_async(&["set", "sub-pos", &p.to_string()])?;
            }
            if mx_diff {
                mpv.command_async(&["set", "sub-margin-x", &mx.to_string()])?;
            }
            if d_diff {
                mpv.command_async(&["set", "sub-delay", &format!("{d:.3}")])?;
            }
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        self.sub_style_cache.set(Some((sc, p, mx, d)));
        Ok(())
    }

    pub fn set_sub_appearance(&self, outline_pct: i32, bg_opacity_pct: i32) -> Result<()> {
        let out_c = outline_pct.clamp(0, 100);
        let bg_c = bg_opacity_pct.clamp(0, 100);
        let prev = self.sub_appearance_cache.get();
        let out_diff = prev.map(|(o, _)| o != out_c).unwrap_or(true);
        let bg_diff = prev.map(|(_, b)| b != bg_c).unwrap_or(true);
        if !(out_diff || bg_diff) {
            return Ok(());
        }
        if let Some(mpv) = self.mpv.borrow().as_ref() {
            mpv.drain_events();
            if out_diff {
                let border_size = (out_c as f64 / 100.0) * 4.5;
                mpv.command_async(&["set", "sub-border-size", &format!("{border_size:.3}")])?;
            }
            if bg_diff {
                let back_color = format_mpv_sub_back_color(bg_c);
                mpv.command_async(&["set", "sub-back-color", &back_color])?;
            }
        } else if self.dll_path.is_none() {
            bail!("libmpv-2.dll не загружена");
        }
        self.sub_appearance_cache.set(Some((out_c, bg_c)));
        Ok(())
    }

    pub fn frame_step(&self, forward: bool) -> Result<()> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        self.pending_seek.set(None);
        let cmd = if forward {
            "frame-step"
        } else {
            "frame-back-step"
        };
        mpv.command(&[cmd])?;
        self.intended_playing.set(false);
        Ok(())
    }

    pub fn set_ab_loop_point(&self, is_b: bool) -> Result<f64> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        let pos = mpv.get_property_double("time-pos").unwrap_or(0.0).max(0.0);
        let prop = if is_b { "ab-loop-b" } else { "ab-loop-a" };
        mpv.set_property_double(prop, pos)?;
        Ok(pos)
    }

    pub fn clear_ab_loop(&self) -> Result<()> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        mpv.set_property_string("ab-loop-a", "no")?;
        mpv.set_property_string("ab-loop-b", "no")?;
        Ok(())
    }

    pub fn toggle_mute(&mut self) -> Result<bool> {
        let next = {
            let guard = self.mpv.borrow();
            if let Some(mpv) = guard.as_ref() {
                let current = mpv.get_property_flag("mute").unwrap_or(self.state.muted);
                let next = !current;
                mpv.set_property_flag("mute", next)?;
                next
            } else if self.dll_path.is_some() {
                !self.state.muted
            } else {
                bail!("libmpv-2.dll не загружена");
            }
        };
        self.state.muted = next;
        Ok(next)
    }

    pub fn tracks(&self) -> (Vec<MediaTrack>, Vec<MediaTrack>) {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let count = mpv.get_property_i64("track-list/count").unwrap_or(0).max(0);
        let mut audio = Vec::new();
        let mut subs = Vec::new();
        let mut any_sub_selected = false;

        for i in 0..count {
            let Some(kind) = mpv.get_property_string(&format!("track-list/{i}/type")) else {
                continue;
            };
            let id = mpv
                .get_property_i64(&format!("track-list/{i}/id"))
                .unwrap_or(0);
            let lang = mpv.get_property_string(&format!("track-list/{i}/lang"));
            let title = mpv.get_property_string(&format!("track-list/{i}/title"));
            let codec = mpv.get_property_string(&format!("track-list/{i}/codec"));
            let selected = mpv
                .get_property_flag(&format!("track-list/{i}/selected"))
                .unwrap_or(false);

            let item = MediaTrack {
                id,
                label: format_track_label(id, lang, title, codec),
                selected,
            };

            match kind.as_str() {
                "audio" => audio.push(item),
                "sub" => {
                    if selected {
                        any_sub_selected = true;
                    }
                    subs.push(item);
                }
                _ => {}
            }
        }

        if !subs.is_empty() {
            subs.insert(
                0,
                MediaTrack {
                    id: 0,
                    label: "Off".into(),
                    selected: !any_sub_selected,
                },
            );
        }

        (audio, subs)
    }

    pub fn select_audio_track(&self, id: i64) -> Result<()> {
        self.sync_audio_filter_graph_if_dirty();
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        let val = if id <= 0 {
            "no".to_string()
        } else {
            id.to_string()
        };
        mpv.set_property_string("aid", &val)?;
        info!(aid = %val, "Switched audio track");
        Ok(())
    }

    pub fn add_subtitle_file(&self, path: &Path) -> Result<String> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        let path_str = path.to_string_lossy();
        mpv.command(&["sub-add", &path_str, "select"])?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path_str.into_owned());
        info!(sub = %name, "Loaded external subtitles");
        Ok(name)
    }

    pub fn select_sub_track(&self, id: i64) -> Result<()> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Err(self.mpv_unavailable_err());
        };
        let val = if id <= 0 {
            "no".to_string()
        } else {
            id.to_string()
        };
        mpv.set_property_string("sid", &val)?;
        info!(sid = %val, "Switched subtitle track");
        Ok(())
    }

    pub fn chapters(&self) -> Vec<MediaChapter> {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return Vec::new();
        };
        let count = mpv
            .get_property_i64("chapter-list/count")
            .unwrap_or(0)
            .max(0);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let title = mpv
                .get_property_string(&format!("chapter-list/{i}/title"))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Глава {}", i + 1));
            let start_sec = mpv
                .get_property_double(&format!("chapter-list/{i}/time"))
                .unwrap_or(0.0)
                .max(0.0);
            out.push(MediaChapter {
                index: i,
                title,
                start_sec,
            });
        }
        out
    }

    pub fn jump_to_chapter(&self, index: i64) -> Result<()> {
        let chapters = self.chapters();
        let Some(ch) = chapters.into_iter().find(|c| c.index == index) else {
            bail!("Глава #{index} не найдена");
        };
        self.seek_absolute(ch.start_sec)?;
        info!(chapter = index, title = %ch.title, "Jumped to chapter");
        Ok(())
    }

    pub fn skip_opening(&self) -> Result<(String, f64)> {
        let chapters = self.chapters();
        let current = self
            .mpv
            .borrow()
            .as_ref()
            .and_then(|m| m.get_property_i64("chapter"))
            .unwrap_or(-1);

        if current >= 0 {
            if let Some(pos) = chapters.iter().position(|c| c.index == current) {
                if is_opening_title(&chapters[pos].title) {
                    if let Some(next) = chapters.get(pos + 1) {
                        self.seek_absolute(next.start_sec)?;
                        return Ok((
                            format!("Пропущен опенинг -> {}", next.title),
                            next.start_sec,
                        ));
                    }
                }
            }
        }

        let m = self.metrics();
        let raw_target = (m.position + 85.0).max(0.0);
        let target = if m.duration > 0.0 {
            raw_target.min(m.duration)
        } else {
            raw_target
        };
        self.seek_absolute(target)?;
        Ok(("Пропуск +85 сек".into(), target))
    }

    pub fn quality_info(&self) -> MediaQuality {
        let guard = self.mpv.borrow();
        let Some(mpv) = guard.as_ref() else {
            return MediaQuality::default();
        };

        let v_h = mpv.get_property_i64("video-params/h").unwrap_or(0);
        let v_codec = mpv.get_property_string("video-codec").unwrap_or_default();
        let fps = mpv
            .get_property_double("estimated-vf-fps")
            .or_else(|| mpv.get_property_double("container-fps"))
            .unwrap_or(0.0);

        let a_codec = mpv
            .get_property_string("audio-codec-name")
            .unwrap_or_default()
            .to_uppercase();
        let rate = mpv.get_property_i64("audio-params/samplerate").unwrap_or(0);
        let ch_count = mpv
            .get_property_i64("audio-params/channel-count")
            .unwrap_or(0);
        let a_fmt = mpv
            .get_property_string("audio-params/format")
            .unwrap_or_default();

        if v_h > 0 && !is_still_album_art(&v_codec, fps) {
            let badge = if v_h >= 2100 {
                "4K".to_string()
            } else if v_h >= 1400 {
                "1440p".to_string()
            } else if v_h >= 1000 {
                "1080p".to_string()
            } else if v_h >= 700 {
                "720p".to_string()
            } else {
                format!("{v_h}p")
            };

            let short_vc = v_codec
                .split_whitespace()
                .next()
                .unwrap_or("VIDEO")
                .to_uppercase();
            let line1 = if fps > 1.0 {
                format!("{short_vc} • {:.0} fps", fps.round())
            } else {
                short_vc
            };
            let ch_str = match ch_count {
                0 => String::new(),
                1 => "Mono".into(),
                2 => "Stereo".into(),
                n => format!("{n}ch"),
            };
            let line2 = match (a_codec.is_empty(), ch_str.is_empty()) {
                (false, false) => format!("{a_codec} · {ch_str}"),
                (false, true) => a_codec,
                _ => String::new(),
            };

            return MediaQuality {
                badge,
                line1,
                line2,
                is_hires: false,
            };
        }

        // Аудио-режим (строгий критерий Hi-Res: lossless и > 48 kHz или >= 24-bit)
        if rate > 0 {
            return classify_audio_quality(&a_codec, rate as u32, ch_count, &a_fmt);
        }

        MediaQuality::default()
    }

    pub fn shutdown(&mut self) {
        self.unload_mpv();
    }

    pub fn state(&self) -> &PlayerState {
        &self.state
    }
}

impl Default for PlayerEngine {
    fn default() -> Self {
        Self::new()
    }
}

pub fn format_mpv_sub_back_color(bg_opacity_pct: i32) -> String {
    let alpha = ((bg_opacity_pct.clamp(0, 100) as f64 / 100.0) * 255.0).round() as u8;
    format!("#{alpha:02X}08080C")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standby_engine(with_dll: bool, eq_bypass: bool) -> PlayerEngine {
        PlayerEngine {
            dll_path: with_dll.then(|| PathBuf::from("libmpv-2.dll")),
            video_wid: None,
            mpv: RefCell::new(None),
            state: PlayerState::default(),
            backend_info: String::new(),
            soxr_enabled: Cell::new(true),
            audio_dither: Cell::new(true),
            wasapi_exclusive: Cell::new(false),
            gapless_audio: Cell::new(true),
            replaygain_mode: RefCell::new("no".into()),
            audio_device: RefCell::new("auto".into()),
            loop_file: Cell::new(false),
            eq_bands: [0.0; EQ_BAND_COUNT],
            eq_auto_preamp: false,
            eq_bypass,
            autoeq_name: None,
            autoeq_preamp_db: 0.0,
            autoeq_filters: Vec::new(),
            audio_norm: false,
            applied_af_graph: RefCell::new(String::new()),
            eq_nodes_mounted: Cell::new(false),
            eq_preamp_mounted: Cell::new(false),
            af_dirty: Cell::new(false),
            cached_audio_devices: RwLock::new(Vec::new()),
            pending_seek: Cell::new(None),
            intended_playing: Cell::new(false),
            video_eq_cache: Cell::new((0, 0, 0, 0)),
            video_aspect: RefCell::new("auto".into()),
            video_zoom_cache: Cell::new(0.0),
            hdr_mode: RefCell::new("auto".into()),
            sub_visible: Cell::new(true),
            sub_style_cache: Cell::new(None),
            sub_appearance_cache: Cell::new(None),
        }
    }

    #[test]
    fn sanitize_and_autoeq_normalization_guard_bad_inputs() {
        assert_eq!(sanitize_eq_band(f32::NAN), 0.0);
        assert_eq!(sanitize_eq_band(18.0), 12.0);
        assert_eq!(sanitize_eq_band(-18.0), -12.0);
        assert_eq!(sanitize_eq_band(-2.5), -2.5);

        let (n, p, f) = normalize_autoeq_input(Some("  ".into()), -5.0, vec!["eq".into()]);
        assert_eq!((n, p, f), (None, 0.0, Vec::new()));

        let (n2, p2, f2) = normalize_autoeq_input(
            Some("HD 600".into()),
            -30.0,
            vec!["  ".into(), "lowshelf=f=105".into()],
        );
        assert_eq!(n2.as_deref(), Some("HD 600"));
        assert_eq!(p2, -24.0);
        assert_eq!(f2, vec!["lowshelf=f=105".to_string()]);
    }

    #[test]
    fn video_eq_delta_emits_only_changed_properties() {
        let same: Vec<_> = video_eq_delta((10, -5, 0, 20), (10, -5, 0, 20))
            .into_iter()
            .flatten()
            .collect();
        assert!(same.is_empty());

        let one: Vec<_> = video_eq_delta((0, 0, 0, 0), (15, 0, 0, 0))
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(one, vec![("brightness", 15)]);

        let two: Vec<_> = video_eq_delta((15, 0, -4, 0), (15, 8, -4, -12))
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(two, vec![("contrast", 8), ("saturation", -12)]);
    }

    #[test]
    fn sub_back_color_formats_argb_hex() {
        assert_eq!(format_mpv_sub_back_color(0), "#0008080C");
        assert_eq!(format_mpv_sub_back_color(50), "#8008080C");
        assert_eq!(format_mpv_sub_back_color(100), "#FF08080C");
        assert_eq!(format_mpv_sub_back_color(150), "#FF08080C");
    }

    #[test]
    fn pending_seek_prevents_snapback_until_settled_or_expired() {
        assert_eq!(resolve_reported_position(12.0, None), (12.0, false));
        assert_eq!(
            resolve_reported_position(10.0, Some((15.0, false))),
            (15.0, false)
        );
        assert_eq!(
            resolve_reported_position(15.2, Some((15.0, false))),
            (15.2, true)
        );
        assert_eq!(
            resolve_reported_position(10.0, Some((15.0, true))),
            (10.0, true)
        );
    }

    #[test]
    fn audio_quality_never_marks_lossy_floatp_as_hires_or_24bit() {
        let mp3 = classify_audio_quality("MP3", 44_100, 2, "floatp");
        assert!(!mp3.is_hires);
        assert_eq!(mp3.badge, "MP3");
        assert_eq!(mp3.line1, "44.1 kHz");

        let opus = classify_audio_quality("OPUS", 48_000, 2, "floatp");
        assert!(!opus.is_hires);
        assert_eq!(opus.line1, "48 kHz");

        let cd_flac = classify_audio_quality("FLAC", 44_100, 2, "s16");
        assert!(!cd_flac.is_hires);
        assert_eq!(cd_flac.badge, "FLAC");
        assert_eq!(cd_flac.line1, "16-bit · 44.1 kHz");

        let hires_24 = classify_audio_quality("FLAC", 44_100, 2, "s32");
        assert!(hires_24.is_hires);
        assert_eq!(hires_24.badge, "Hi-Res");
        assert_eq!(hires_24.line1, "24-bit · 44.1 kHz");

        let hires_96 = classify_audio_quality("FLAC", 96_000, 2, "s16");
        assert!(hires_96.is_hires);
        assert_eq!(hires_96.badge, "Hi-Res");
        assert_eq!(hires_96.line1, "16-bit · 96 kHz");
    }

    #[test]
    fn source_bits_hint_strips_lossy_codecs_and_keeps_lossless() {
        for lossy in ["AC3", "EAC3", "AAC", "MP3", "OPUS", "VORBIS"] {
            assert_eq!(resolve_source_bits_hint(lossy, "floatp"), None);
            assert_eq!(resolve_source_bits_hint(lossy, "s32"), None);
            assert_eq!(resolve_source_bits_hint(lossy, "s16"), None);
        }
        assert_eq!(resolve_source_bits_hint("FLAC", "s16"), Some(16));
        assert_eq!(resolve_source_bits_hint("FLAC", "s32"), Some(24));
        assert_eq!(resolve_source_bits_hint("ALAC", "s32"), Some(24));
        assert_eq!(resolve_source_bits_hint("PCM_S24LE", "s32"), Some(24));
    }

    #[test]
    fn eq_updates_while_bypassed_do_not_mark_af_dirty() {
        let mut engine = standby_engine(false, true);

        assert!(engine.set_eq_band_live(3, 4.5).is_ok());
        assert_eq!(engine.eq_bands()[3], 4.5);
        assert!(!engine.af_dirty.get());

        let mut next = [0.0; EQ_BAND_COUNT];
        next[0] = 3.0;
        next[14] = -2.0;
        assert!(engine.set_eq_bands(&next).is_ok());
        assert_eq!(engine.eq_bands(), next);
        assert!(!engine.af_dirty.get());
    }

    #[test]
    fn standby_engine_buffers_hifi_and_video_settings_without_loading_mpv() {
        let mut engine = standby_engine(true, false);
        assert!(engine.is_ready());
        assert!(!engine.is_loaded());

        assert_eq!(engine.set_volume(65.0).unwrap(), 65.0);
        assert!(engine.toggle_mute().unwrap());
        assert!(engine.set_soxr_and_dither(false, false).is_ok());
        assert!(engine.set_wasapi_exclusive(true).is_ok());
        assert!(engine.set_replaygain("album").is_ok());
        assert!(engine.set_audio_device("wasapi/{dac-1}").is_ok());
        assert_eq!(engine.current_audio_device(), "wasapi/{dac-1}");
        assert!(engine.set_video_eq(10, -5, 0, 15).is_ok());
        assert!(engine.set_hdr_tone_mapping("bt.2390").is_ok());
        assert!(!engine.is_loaded());

        engine.unload_mpv();
        assert_eq!(engine.current_audio_device(), "wasapi/{dac-1}");
        assert_eq!(engine.state().volume, 65.0);
        assert!(engine.state().muted);
    }

    #[test]
    fn non_finite_inputs_and_standby_errors_are_guarded() {
        let mut engine = standby_engine(true, false);
        assert_eq!(engine.set_volume(72.0).unwrap(), 72.0);
        assert_eq!(engine.set_volume(f64::NAN).unwrap(), 72.0);
        assert_eq!(engine.state().volume, 72.0);

        assert!(engine.set_speed(f64::NAN).is_ok());
        assert!(engine.seek_relative(f64::NAN).is_ok());
        assert!(engine.seek_absolute(f64::INFINITY).is_ok());

        assert!(engine.set_sub_style(f64::NAN, 90, 20, f64::NAN).is_ok());
        assert_eq!(engine.sub_style_cache.get(), Some((1.0, 90, 20, 0.0)));

        engine.set_paused(false).unwrap();
        assert!(engine.state().playing);
        engine.set_paused(true).unwrap();
        assert!(!engine.state().playing);

        let err = engine.toggle_play().unwrap_err().to_string();
        assert!(err.contains("режиме ожидания"), "unexpected err: {err}");
    }
}
