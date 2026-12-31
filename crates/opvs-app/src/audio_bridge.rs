use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use mod_audio::{
    build_signal_path, compute_waveform, is_lossless_codec, parse_autoeq_txt, read_audio_metadata,
    render_waveform_rgba, AudioMetadata, CueSheet, CueTrack, SignalPath, SignalPathInput,
    WaveformBin, WaveformCache, WaveformCacheStats, DEFAULT_WAVEFORM_BINS,
};
use opvs_core::{AudioDeviceProfile, AudioHifiSettings};
use opvs_player::PlayerEngine;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tracing::warn;

const WAVE_TEX_W: u32 = 2200;
const WAVE_TEX_H: u32 = 68;

/// Состояние открытого `.cue`-альбома с текущей активной дорожкой.
#[derive(Debug, Clone)]
pub(crate) struct ActiveCueState {
    pub(crate) sheet: CueSheet,
    pub(crate) current_index: usize,
}

impl ActiveCueState {
    pub(crate) fn from_sheet(sheet: CueSheet) -> Self {
        Self {
            sheet,
            current_index: 0,
        }
    }

    pub(crate) fn current_track(&self) -> Option<&CueTrack> {
        self.sheet.tracks.get(self.current_index)
    }

    pub(crate) fn step(&mut self, delta: isize) -> Option<&CueTrack> {
        let len = self.sheet.tracks.len();
        if len == 0 {
            return None;
        }
        let next = self.current_index as isize + delta;
        if next < 0 || next as usize >= len {
            return None;
        }
        self.current_index = next as usize;
        self.sheet.tracks.get(self.current_index)
    }

    pub(crate) fn jump_to(&mut self, index: usize) -> Option<&CueTrack> {
        if index >= self.sheet.tracks.len() {
            return None;
        }
        self.current_index = index;
        self.sheet.tracks.get(self.current_index)
    }

    pub(crate) fn track_end_sec(track: &CueTrack) -> Option<f64> {
        track.duration_sec.map(|d| track.start_sec + d)
    }

    pub(crate) fn display_title(&self) -> String {
        let Some(track) = self.current_track() else {
            return self.sheet.title.clone();
        };
        if !track.title.is_empty() {
            track.title.clone()
        } else {
            format!("Track {:02}", track.number)
        }
    }

    pub(crate) fn display_artist(&self) -> String {
        self.current_track()
            .filter(|t| !t.performer.is_empty())
            .map(|t| t.performer.clone())
            .unwrap_or_else(|| self.sheet.performer.clone())
    }

    pub(crate) fn position_label(&self) -> String {
        format!(
            "CUE {}/{}",
            self.current_index + 1,
            self.sheet.tracks.len().max(1)
        )
    }
}

/// Результат фоновой загрузки обложки/тегов и двухслойного Waveform.
pub(crate) enum AudioAssetResult {
    Metadata {
        generation: u64,
        meta: Option<AudioMetadata>,
    },
    Waveform {
        generation: u64,
        bins: Vec<WaveformBin>,
        width: u32,
        height: u32,
        bg_rgba: Vec<u8>,
        fg_rgba: Vec<u8>,
    },
    WaveformUnavailable {
        generation: u64,
    },
}

fn render_waveform_layers(
    bins: &[WaveformBin],
    accent_rgb: [u8; 3],
    is_light: bool,
) -> (Vec<u8>, Vec<u8>) {
    let (bg_peak, bg_rms) = if is_light {
        ([20, 20, 28, 56], [20, 20, 28, 132])
    } else {
        ([255, 255, 255, 76], [255, 255, 255, 158])
    };
    let fg_peak = [accent_rgb[0], accent_rgb[1], accent_rgb[2], 150];
    let fg_rms = [accent_rgb[0], accent_rgb[1], accent_rgb[2], 255];

    let bg_rgba = render_waveform_rgba(bins, WAVE_TEX_W, WAVE_TEX_H, bg_peak, bg_rms);
    let fg_rgba = render_waveform_rgba(bins, WAVE_TEX_W, WAVE_TEX_H, fg_peak, fg_rms);
    (bg_rgba, fg_rgba)
}

/// Управляет фоновым расчётом обложек и волн с мгновенной отменой, дисковым LRU-кэшем
/// и перекраской активной волны на лету при смене скина/акцента.
pub(crate) struct AudioAssetLoader {
    generation: u64,
    active_cancel: Arc<AtomicBool>,
    cache_path: PathBuf,
    cache: Arc<Mutex<WaveformCache>>,
    active_bins: Option<Vec<WaveformBin>>,
}

impl AudioAssetLoader {
    pub(crate) fn new(cache_path: PathBuf) -> Self {
        let cache = WaveformCache::load_or_default(&cache_path);
        Self {
            generation: 0,
            active_cancel: Arc::new(AtomicBool::new(false)),
            cache_path,
            cache: Arc::new(Mutex::new(cache)),
            active_bins: None,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn cancel_current(&mut self) {
        self.active_cancel.store(true, Ordering::Release);
        self.generation = self.generation.wrapping_add(1);
        self.active_bins = None;
    }

    pub(crate) fn set_active_bins(&mut self, generation: u64, bins: Vec<WaveformBin>) {
        if generation == self.generation {
            self.active_bins = if bins.is_empty() { None } else { Some(bins) };
        }
    }

    pub(crate) fn clear_active_bins(&mut self, generation: u64) {
        if generation == self.generation {
            self.active_bins = None;
        }
    }

    /// Возвращает статистику LRU-кэша волн и реальный размер файла кэша на диске.
    pub(crate) fn wave_cache_stats(&self) -> (WaveformCacheStats, u64) {
        let stats = self.cache.lock().unwrap_or_else(|e| e.into_inner()).stats();
        let disk_bytes = fs::metadata(&self.cache_path).map(|m| m.len()).unwrap_or(0);
        (stats, disk_bytes)
    }

    /// Очищает LRU-кэш волн в памяти и удаляет `opvs_wave_cache.json` с диска под локом.
    pub(crate) fn clear_wave_cache(&self) -> (WaveformCacheStats, u64) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let disk_bytes = fs::metadata(&self.cache_path).map(|m| m.len()).unwrap_or(0);
        let prev = guard.clear();
        let _ = fs::remove_file(&self.cache_path);
        let _ = fs::remove_file(self.cache_path.with_extension("json.tmp"));
        (prev, disk_bytes)
    }

    /// Мгновенно перекрашивает уже загруженную волну под новый акцент/светлую тему без повторного декодирования.
    pub(crate) fn rerender_active_waveform(
        &self,
        accent_rgb: [u8; 3],
        is_light: bool,
    ) -> Option<(Image, Image)> {
        let bins = self.active_bins.as_deref()?;
        if bins.is_empty() {
            return None;
        }
        let (bg_rgba, fg_rgba) = render_waveform_layers(bins, accent_rgb, is_light);
        let bg_img = rgba_to_slint_image(&bg_rgba, WAVE_TEX_W, WAVE_TEX_H)?;
        let fg_img = rgba_to_slint_image(&fg_rgba, WAVE_TEX_W, WAVE_TEX_H)?;
        Some((bg_img, fg_img))
    }

    pub(crate) fn request(
        &mut self,
        audio_path: PathBuf,
        cue_range: Option<(f64, f64)>,
        accent_rgb: [u8; 3],
        is_light: bool,
        tx: Sender<AudioAssetResult>,
    ) {
        self.active_cancel.store(true, Ordering::Release);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Arc::clone(&cancel);
        let cache = Arc::clone(&self.cache);
        let cache_path = self.cache_path.clone();

        let _ = std::thread::Builder::new()
            .name("opvs-audio-asset".into())
            .spawn(move || {
                // 1. Быстрый проход: теги, битность и обложка (появляются почти мгновенно)
                if !cancel.load(Ordering::Relaxed) {
                    let meta = read_audio_metadata(&audio_path, 1024).ok();
                    if !cancel.load(Ordering::Relaxed) {
                        let _ = tx.send(AudioAssetResult::Metadata { generation, meta });
                    }
                }

                if cancel.load(Ordering::Relaxed) {
                    return;
                }

                // 2. Волна: сначала проверяем дисковый LRU-кэш, при промахе считаем на чистом symphonia
                let cached = cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&audio_path);

                let wf_opt = if let Some(hit) = cached {
                    Some(hit)
                } else {
                    match compute_waveform(&audio_path, 0, &cancel) {
                        Ok(Some(wf)) => {
                            let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
                            c.insert(&audio_path, wf.clone());
                            let _ = c.save(&cache_path);
                            Some(wf)
                        }
                        Ok(None) => None,
                        Err(err) => {
                            warn!(
                                file = %audio_path.display(),
                                error = %err,
                                "Waveform skipped for file"
                            );
                            None
                        }
                    }
                };

                if cancel.load(Ordering::Relaxed) {
                    return;
                }

                if let Some(wf) = wf_opt {
                    let bins = match cue_range {
                        Some((s, e)) if e > s + 0.1 => wf.slice_range(s, e, DEFAULT_WAVEFORM_BINS),
                        _ => wf.bins(),
                    };
                    if bins.is_empty() {
                        let _ = tx.send(AudioAssetResult::WaveformUnavailable { generation });
                        return;
                    }
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }

                    let (bg_rgba, fg_rgba) = render_waveform_layers(&bins, accent_rgb, is_light);

                    if !cancel.load(Ordering::Relaxed) {
                        let _ = tx.send(AudioAssetResult::Waveform {
                            generation,
                            bins,
                            width: WAVE_TEX_W,
                            height: WAVE_TEX_H,
                            bg_rgba,
                            fg_rgba,
                        });
                    }
                } else {
                    let _ = tx.send(AudioAssetResult::WaveformUnavailable { generation });
                }
            });
    }
}

pub(crate) fn rgba_to_slint_image(rgba: &[u8], width: u32, height: u32) -> Option<Image> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    Some(Image::from_rgba8(buf))
}

pub(crate) fn format_audio_tech_line(meta: &AudioMetadata) -> String {
    let mut parts = Vec::new();
    if !meta.codec.is_empty() {
        parts.push(meta.codec.clone());
    }
    if let Some(bits) = meta.bit_depth {
        parts.push(format!("{bits}-bit"));
    }
    if meta.sample_rate > 0 {
        let khz = meta.sample_rate as f64 / 1000.0;
        let rate_str = if (khz - khz.round()).abs() < 0.05 {
            format!("{:.0} kHz", khz.round())
        } else {
            format!("{khz:.1} kHz")
        };
        parts.push(rate_str);
    }
    if meta.bitrate_kbps > 0 {
        parts.push(format!("{} kbps", meta.bitrate_kbps));
    }
    parts.join(" · ")
}

/// Аккуратно извлекает имя наушников/мониторов из имени файла AutoEQ (`HD 600 ParametricEQ.txt` -> `HD 600`).
pub(crate) fn clean_autoeq_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "AutoEQ".into());
    let trimmed = stem.trim();
    for suffix in [" ParametricEQ", "_ParametricEQ", "-ParametricEQ", " AutoEQ"] {
        if let Some(base) = trimmed.strip_suffix(suffix) {
            if !base.trim().is_empty() {
                return base.trim().to_string();
            }
        }
    }
    if trimmed.is_empty() {
        "AutoEQ".into()
    } else {
        trimmed.to_string()
    }
}

/// Применяет индивидуальный профиль устройства (AutoEQ + 15-полосный EQ + преамп/байпас + нормализация)
/// за одну пересборку графа `lavfi`.
pub(crate) fn apply_device_profile_to_player(
    player: &mut PlayerEngine,
    hifi: &AudioHifiSettings,
    profile: &AudioDeviceProfile,
) -> Option<String> {
    let mut autoeq_name: Option<String> = None;
    let mut autoeq_preamp = 0.0f32;
    let mut autoeq_filters: Vec<String> = Vec::new();

    if !profile.autoeq_name.trim().is_empty() {
        if let Some(saved) = hifi.find_autoeq(&profile.autoeq_name) {
            match parse_autoeq_txt(&saved.name, &saved.raw_txt) {
                Ok(parsed) => {
                    autoeq_preamp = parsed.effective_preamp_db();
                    autoeq_filters = parsed.to_lavfi_filters();
                    if !autoeq_filters.is_empty() {
                        autoeq_name = Some(parsed.name);
                    }
                }
                Err(err) => {
                    warn!("Failed to parse AutoEQ {}: {err}", saved.name);
                }
            }
        }
    }

    if let Err(err) = player.apply_audio_dsp_state(
        &profile.eq_bands,
        profile.eq_auto_preamp,
        profile.eq_bypass,
        autoeq_name.clone(),
        autoeq_preamp,
        autoeq_filters,
        profile.normalization,
    ) {
        warn!("Failed to apply device DSP profile: {err}");
        return None;
    }

    autoeq_name
}

fn resolve_available_audio_device<'a>(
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

/// Применяет все сохранённые Hi-Fi настройки при старте OPVS.
/// Возвращает фактически активированное устройство (`"auto"` при откате протухшего GUID),
/// не затирая сохранённый выбор пользователя в `opvs_config.json`.
pub(crate) fn apply_hifi_to_player(player: &mut PlayerEngine, hifi: &AudioHifiSettings) -> String {
    if !player.is_ready() {
        let dev = hifi.audio_device.trim();
        return if dev.is_empty() {
            "auto".to_string()
        } else {
            dev.to_string()
        };
    }
    let _ = player.set_soxr_and_dither(hifi.soxr_resampler, hifi.audio_dither);
    let _ = player.set_gapless_audio(hifi.gapless);
    let _ = player.set_replaygain(hifi.normalized_replaygain_mode());
    let _ = player.set_wasapi_exclusive(hifi.wasapi_exclusive);

    let effective_dev = if player.is_loaded() {
        let available = player.audio_devices();
        let (candidate_dev, fell_back) =
            resolve_available_audio_device(&hifi.audio_device, &available);
        if fell_back {
            warn!(
                device = %hifi.audio_device.trim(),
                "Saved audio output device not found in live WASAPI list, falling back to auto"
            );
        }

        if candidate_dev != "auto" {
            match player.set_audio_device(candidate_dev) {
                Ok(()) => candidate_dev,
                Err(err) => {
                    warn!(
                        device = %candidate_dev,
                        error = %err,
                        "Failed to select saved audio output device, falling back to auto"
                    );
                    let _ = player.set_audio_device("auto");
                    "auto"
                }
            }
        } else {
            if fell_back {
                let _ = player.set_audio_device("auto");
            }
            "auto"
        }
    } else {
        // Ленивый старт: не поднимаем libmpv ради опроса WASAPI-устройств —
        // валидация сохранённого GUID выполнится в PlayerEngine::ensure_mpv().
        let dev = hifi.audio_device.trim();
        let target = if dev.is_empty() { "auto" } else { dev };
        let _ = player.set_audio_device(target);
        target
    };

    if let Some(prof) = hifi.profile_for_device(effective_dev) {
        apply_device_profile_to_player(player, hifi, prof);
    }
    effective_dev.to_string()
}

fn resolve_live_source_bits(
    source_codec: &str,
    bit_depth_override: Option<u8>,
    source_bits_hint: Option<u8>,
) -> Option<u8> {
    if is_lossless_codec(source_codec) {
        bit_depth_override.or(source_bits_hint)
    } else {
        None
    }
}

/// Строит живую цепочку Signal Path из реальных параметров `libmpv`.
pub(crate) fn build_live_signal_path(
    player: &PlayerEngine,
    bit_depth_override: Option<u8>,
) -> SignalPath {
    let snap = player.audio_path_snapshot();
    let source_bits = resolve_live_source_bits(
        &snap.source_codec,
        bit_depth_override,
        snap.source_bits_hint,
    );
    build_signal_path(&SignalPathInput {
        source_codec: snap.source_codec,
        source_rate: snap.source_rate,
        source_bits,
        source_channels: snap.source_channels,
        output_rate: snap.output_rate,
        output_format: snap.output_format,
        output_device: snap.output_device_label,
        wasapi_exclusive: snap.wasapi_exclusive,
        soxr_enabled: snap.soxr_enabled,
        replaygain_mode: snap.replaygain_mode,
        eq_active: snap.eq_active,
        autoeq_name: snap.autoeq_name,
        normalization_active: snap.normalization_active,
        volume_pct: snap.volume_pct,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_layers_recolor_for_accent_and_theme() {
        let bins = vec![
            WaveformBin {
                peak: 0.9,
                rms: 0.6,
            },
            WaveformBin {
                peak: 0.4,
                rms: 0.25,
            },
        ];
        let (dark_bg, gold_fg) = render_waveform_layers(&bins, [245, 166, 35], false);
        let (light_bg, ruby_fg) = render_waveform_layers(&bins, [225, 54, 84], true);

        assert_eq!(dark_bg.len(), (WAVE_TEX_W * WAVE_TEX_H * 4) as usize);
        assert_ne!(dark_bg, light_bg);
        assert_ne!(gold_fg, ruby_fg);
        assert!(ruby_fg.as_chunks::<4>().0.contains(&[225, 54, 84, 255]));
    }

    #[test]
    fn live_source_bits_strips_lossy_and_keeps_lossless() {
        for lossy in ["AC3", "EAC3", "AAC", "MP3", "OPUS", "VORBIS", ""] {
            assert_eq!(resolve_live_source_bits(lossy, Some(24), Some(24)), None);
        }
        assert_eq!(resolve_live_source_bits("FLAC", None, Some(16)), Some(16));
        assert_eq!(
            resolve_live_source_bits("FLAC", Some(24), Some(16)),
            Some(24)
        );
        assert_eq!(resolve_live_source_bits("ALAC", None, Some(24)), Some(24));
    }

    #[test]
    fn resolve_audio_device_falls_back_on_stale_guid() {
        let live = vec![
            ("auto".to_string(), "Auto".to_string()),
            ("wasapi/{live-1}".to_string(), "USB DAC".to_string()),
        ];
        assert_eq!(resolve_available_audio_device("", &live), ("auto", false));
        assert_eq!(
            resolve_available_audio_device("auto", &live),
            ("auto", false)
        );
        assert_eq!(
            resolve_available_audio_device("wasapi/{live-1}", &live),
            ("wasapi/{live-1}", false)
        );
        assert_eq!(
            resolve_available_audio_device("wasapi/{stale-guid}", &live),
            ("auto", true)
        );
    }
}
