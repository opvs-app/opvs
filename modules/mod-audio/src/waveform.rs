use std::collections::HashMap;
use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Базовое разрешение аудиофильского Waveform для треков и нарезок `.cue`.
pub const DEFAULT_WAVEFORM_BINS: usize = 1100;

const WAVE_CACHE_VERSION: u32 = 2;
const WAVE_CACHE_MAX_ENTRIES: usize = 512;
const WAVE_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaveformBin {
    pub peak: f32,
    pub rms: f32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaveformCacheStats {
    pub entries: usize,
    pub approx_bytes: usize,
}

/// Квадратичное компандирование `[0..1] <-> u8`: даёт ~0.07 dB точности наверху
/// и в ~10 раз больше градаций на тихих хвостах (-40..-20 dBFS) при том же 1 байте на бин.
#[inline]
fn encode_amp(lin: f32) -> u8 {
    (lin.clamp(0.0, 1.0).sqrt() * 255.0).round() as u8
}

#[inline]
fn decode_amp(code: u8) -> f32 {
    let n = (code as f32) / 255.0;
    n * n
}

mod serde_b64_bytes {
    use serde::{de, Deserializer, Serializer};

    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        let (chunks, rem) = bytes.as_chunks::<3>();
        for c in chunks {
            let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push(TABLE[(n & 0x3F) as usize] as char);
        }
        match rem.len() {
            1 => {
                let n = (rem[0] as u32) << 16;
                out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
                out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
                out.push('=');
                out.push('=');
            }
            2 => {
                let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
                out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
                out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
                out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
                out.push('=');
            }
            _ => {}
        }
        out
    }

    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    pub fn decode(s: &str) -> Option<Vec<u8>> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Some(Vec::new());
        }
        if !bytes.len().is_multiple_of(4) {
            return None;
        }
        let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
        for chunk in bytes.as_chunks::<4>().0 {
            let a = val(chunk[0])? as u32;
            let b = val(chunk[1])? as u32;
            let pad_c = chunk[2] == b'=';
            let pad_d = chunk[3] == b'=';
            if pad_c && !pad_d {
                return None;
            }
            let c = if pad_c { 0 } else { val(chunk[2])? as u32 };
            let d = if pad_d { 0 } else { val(chunk[3])? as u32 };
            let n = (a << 18) | (b << 12) | (c << 6) | d;
            out.push(((n >> 16) & 0xFF) as u8);
            if !pad_c {
                out.push(((n >> 8) & 0xFF) as u8);
            }
            if !pad_d {
                out.push((n & 0xFF) as u8);
            }
        }
        Some(out)
    }

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = <String as serde::Deserialize>::deserialize(d)?;
        decode(&encoded).ok_or_else(|| de::Error::custom("invalid base64 waveform payload"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WaveformData {
    pub duration_sec: f64,
    pub sample_rate: u32,
    #[serde(with = "serde_b64_bytes")]
    pub peaks: Vec<u8>,
    #[serde(with = "serde_b64_bytes")]
    pub rms: Vec<u8>,
}

impl WaveformData {
    pub fn len(&self) -> usize {
        self.peaks.len().min(self.rms.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bins(&self) -> Vec<WaveformBin> {
        self.peaks
            .iter()
            .zip(self.rms.iter())
            .map(|(&p, &r)| {
                let peak = decode_amp(p);
                let rms = decode_amp(r).min(peak);
                WaveformBin { peak, rms }
            })
            .collect()
    }

    /// Вырезает и ресемплирует диапазон `[start_sec..end_sec]` в `out_bins` баров (для треков из `.cue`).
    pub fn slice_range(&self, start_sec: f64, end_sec: f64, out_bins: usize) -> Vec<WaveformBin> {
        let total_bins = self.len();
        if total_bins == 0 || out_bins == 0 || self.duration_sec <= 0.0 {
            return Vec::new();
        }
        let start = start_sec.clamp(0.0, self.duration_sec);
        let end = end_sec.clamp(start, self.duration_sec);
        if end <= start {
            return vec![
                WaveformBin {
                    peak: 0.0,
                    rms: 0.0
                };
                out_bins
            ];
        }

        let start_f = (start / self.duration_sec) * (total_bins as f64);
        let end_f = (end / self.duration_sec) * (total_bins as f64);
        let span = (end_f - start_f).max(1.0);

        let mut out = Vec::with_capacity(out_bins);
        for i in 0..out_bins {
            let b0 = (start_f + (i as f64 / out_bins as f64) * span).floor() as usize;
            let b1 = (start_f + ((i + 1) as f64 / out_bins as f64) * span).ceil() as usize;
            let lo = b0.min(total_bins - 1);
            let hi = b1.max(lo + 1).min(total_bins);

            let mut max_p = 0u8;
            let mut sum_rms_sq = 0.0f64;
            let mut count = 0u64;
            for idx in lo..hi {
                max_p = max_p.max(self.peaks[idx]);
                let r = decode_amp(self.rms[idx]) as f64;
                sum_rms_sq += r * r;
                count += 1;
            }
            let peak = decode_amp(max_p);
            let rms = if count > 0 {
                ((sum_rms_sq / count as f64).sqrt() as f32).min(peak)
            } else {
                0.0
            };
            out.push(WaveformBin { peak, rms });
        }
        out
    }
}

/// Подбирает разрешение кэшируемой волны: `1100` штрихов для треков и до `4096` для длинных `.cue`-образов.
pub fn recommended_bins_for_duration(duration_sec: f64) -> usize {
    if duration_sec >= 900.0 {
        ((duration_sec * 1.2).round() as usize).clamp(1400, 4096)
    } else {
        DEFAULT_WAVEFORM_BINS
    }
}

#[inline]
fn db_norm(lin: f32, floor_db: f32) -> f32 {
    if lin <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * lin.log10();
    ((db - floor_db) / -floor_db).clamp(0.0, 1.0)
}

fn percentile_sorted(sorted: &[f32], q: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[inline]
fn scale_alpha(color: [u8; 4], pct: u16) -> [u8; 4] {
    [
        color[0],
        color[1],
        color[2],
        ((color[3] as u16 * pct) / 100).min(255) as u8,
    ]
}

/// Рендерит высокодетализированную двухслойную волну (`Peak` снаружи + контрастное `RMS`-ядро внутри)
/// с перцептивной дБ-динамикой и мягким отражением в RGBA8-буфер.
/// Генерирует две статичные текстуры (`unplayed` и `played`), которые GPU режет по `progress`.
pub fn render_waveform_rgba(
    bins: &[WaveformBin],
    width: u32,
    height: u32,
    peak_rgba: [u8; 4],
    rms_rgba: [u8; 4],
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    if bins.is_empty() || w < 2 || h < 4 {
        return buf;
    }

    let base_y = ((h as f32) * 0.70).round().clamp(2.0, (h - 2) as f32) as usize;
    let max_up = base_y.saturating_sub(1) as f32;
    let max_dn = h.saturating_sub(base_y + 1) as f32;

    // Опорные перцентили трека: сохраняем динамику громкого мастеринга (без клиппующего забора)
    // и мягко поднимаем очень тихие записи без вытягивания шума.
    let mut peaks_sorted: Vec<f32> = bins.iter().map(|b| b.peak.clamp(0.0, 1.0)).collect();
    let mut rms_sorted: Vec<f32> = bins.iter().map(|b| b.rms.clamp(0.0, 1.0)).collect();
    peaks_sorted.sort_unstable_by(f32::total_cmp);
    rms_sorted.sort_unstable_by(f32::total_cmp);

    let peak_ref = percentile_sorted(&peaks_sorted, 0.99);
    let gain = if peak_ref > 0.02 {
        (0.98 / peak_ref).clamp(0.5, 4.0)
    } else {
        1.0
    };
    let rms_ref = (percentile_sorted(&rms_sorted, 0.96) * gain).clamp(0.20, 0.85);
    let loudness_density = ((rms_ref - 0.28) / 0.35).clamp(0.0, 1.0);

    let gap_peak = scale_alpha(peak_rgba, 30);
    let gap_rms = scale_alpha(rms_rgba, 32);
    let refl_peak = scale_alpha(peak_rgba, 36);
    let refl_rms = scale_alpha(rms_rgba, 46);
    let gap_refl_peak = scale_alpha(refl_peak, 30);
    let gap_refl_rms = scale_alpha(refl_rms, 32);
    let axis_color = scale_alpha(peak_rgba, 45);

    // Тонкая базовая ось 1px между верхней волной и отражением (рисуем до заимствования buf в paint_col)
    for x in 0..w {
        let idx = (base_y * w + x) * 4;
        buf[idx] = axis_color[0];
        buf[idx + 1] = axis_color[1];
        buf[idx + 2] = axis_color[2];
        buf[idx + 3] = axis_color[3];
    }

    let bar_count = bins.len().min(w);
    let mut paint_col = |x: usize, y_lo: usize, y_hi: usize, color: [u8; 4]| {
        if x >= w || color[3] == 0 {
            return;
        }
        let lo = y_lo.min(h);
        let hi = y_hi.min(h);
        for y in lo..hi {
            let idx = (y * w + x) * 4;
            buf[idx] = color[0];
            buf[idx + 1] = color[1];
            buf[idx + 2] = color[2];
            buf[idx + 3] = color[3];
        }
    };

    for i in 0..bar_count {
        let b_lo = (i * bins.len()) / bar_count;
        let b_hi = (((i + 1) * bins.len()) / bar_count)
            .max(b_lo + 1)
            .min(bins.len());

        let mut peak = 0.0f32;
        let mut sum_rms_sq = 0.0f32;
        for b in &bins[b_lo..b_hi] {
            if b.peak > peak {
                peak = b.peak;
            }
            sum_rms_sq += b.rms * b.rms;
        }
        let rms = (sum_rms_sq / (b_hi - b_lo) as f32)
            .sqrt()
            .min(peak)
            .clamp(0.0, 1.0);
        let p = (peak.clamp(0.0, 1.0) * gain).clamp(0.0, 1.0);
        let r = (rms * gain).min(p).clamp(0.0, 1.0);

        // 1. Внешняя огибающая Peak (дБ-шкала + деликатная разгрузка клиппующего потолка по RMS)
        let p_shaped = db_norm(p, -48.0).powf(1.65);
        let r_rel = (r / rms_ref).clamp(0.0, 1.0);
        let crest_relief = ((p - r) / p.max(1e-4)).clamp(0.0, 1.0);
        let ceiling_mod =
            1.0 - loudness_density * 0.16 * (1.0 - r_rel) * (1.0 - crest_relief * 0.5);
        let vis_peak = (p_shaped * ceiling_mod).clamp(0.0, 1.0);

        // 2. Внутреннее ядро RMS (комбинация дБ и относительной энергии — чётко отделяет куплет от припева)
        let r_db = db_norm(r, -44.0).powf(1.85);
        let r_body = (0.40 * r_db + 0.60 * r_rel.powf(1.15)).clamp(0.0, 1.0);
        let vis_rms = if p > 0.004 {
            (r_body * 0.82).min(vis_peak * 0.88)
        } else {
            0.0
        };

        let up_peak = (vis_peak * max_up).round().max(1.0) as usize;
        let up_rms = (vis_rms * max_up).round() as usize;
        let dn_peak = (vis_peak * max_dn).round().max(1.0) as usize;
        let dn_rms = (vis_rms * max_dn).round() as usize;

        let x0 = (i * w) / bar_count;
        let x1 = ((i + 1) * w) / bar_count;
        let span = x1.saturating_sub(x0);
        let refl_start = (base_y + 1).min(h);

        let draw_stroke =
            |x: usize,
             pk_c: [u8; 4],
             rm_c: [u8; 4],
             rpk_c: [u8; 4],
             rrm_c: [u8; 4],
             paint: &mut dyn FnMut(usize, usize, usize, [u8; 4])| {
                paint(x, base_y.saturating_sub(up_peak), base_y, pk_c);
                if up_rms > 0 {
                    paint(x, base_y.saturating_sub(up_rms), base_y, rm_c);
                }
                paint(x, refl_start, (refl_start + dn_peak).min(h), rpk_c);
                if dn_rms > 0 {
                    paint(x, refl_start, (refl_start + dn_rms).min(h), rrm_c);
                }
            };

        if span >= 3 {
            for x in x0..(x1 - 1) {
                draw_stroke(x, peak_rgba, rms_rgba, refl_peak, refl_rms, &mut paint_col);
            }
        } else if span == 2 {
            // 1px чёткая игла + 1px мягкий спад (убирает муар при даунскейле на OpenGL)
            draw_stroke(x0, peak_rgba, rms_rgba, refl_peak, refl_rms, &mut paint_col);
            draw_stroke(
                x0 + 1,
                gap_peak,
                gap_rms,
                gap_refl_peak,
                gap_refl_rms,
                &mut paint_col,
            );
        } else if x0 < w {
            draw_stroke(x0, peak_rgba, rms_rgba, refl_peak, refl_rms, &mut paint_col);
        }
    }

    buf
}

struct SubBlock {
    peak: f32,
    sum_sq: f64,
    samples: u64,
}

fn resample_subblocks(blocks: &[SubBlock], target_bins: usize) -> (Vec<u8>, Vec<u8>) {
    if blocks.is_empty() || target_bins == 0 {
        return (Vec::new(), Vec::new());
    }

    let mut raw_peaks = Vec::with_capacity(target_bins);
    let mut raw_rms = Vec::with_capacity(target_bins);
    let mut global_peak = 0.0f32;

    for i in 0..target_bins {
        let start = (i * blocks.len()) / target_bins;
        let end = (((i + 1) * blocks.len()) / target_bins)
            .max(start + 1)
            .min(blocks.len());

        let mut bin_peak = 0.0f32;
        let mut sum_sq = 0.0f64;
        let mut samples = 0u64;
        for b in &blocks[start..end] {
            if b.peak > bin_peak {
                bin_peak = b.peak;
            }
            sum_sq += b.sum_sq;
            samples += b.samples;
        }
        let bin_rms = if samples > 0 {
            (sum_sq / samples as f64).sqrt() as f32
        } else {
            0.0
        };
        if bin_peak > global_peak {
            global_peak = bin_peak;
        }
        raw_peaks.push(bin_peak);
        raw_rms.push(bin_rms.min(bin_peak));
    }

    // Нормализуем только если сигнал вышел выше 1.0 (inter-sample float пики)
    let scale = if global_peak > 1.0 {
        1.0 / global_peak
    } else {
        1.0
    };

    let peaks = raw_peaks
        .into_iter()
        .map(|p| encode_amp(p * scale))
        .collect();
    let rms = raw_rms.into_iter().map(|r| encode_amp(r * scale)).collect();

    (peaks, rms)
}

/// Декодирует аудиофайл через чистый `symphonia` и строит двухслойную волну (`Peak + RMS`).
/// Возвращает `Ok(None)`, если вычисление было отменено через `cancel`.
pub fn compute_waveform(
    path: &Path,
    target_bins: usize,
    cancel: &AtomicBool,
) -> Result<Option<WaveformData>> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let file =
        File::open(path).with_context(|| format!("Не удалось открыть файл {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .with_context(|| format!("Symphonia не распознала контейнер {}", path.display()))?;

    let mut format = probed.format;
    let Some(track) = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
    else {
        bail!("В файле {} не найдена аудиодорожка", path.display());
    };

    let track_id = track.id;
    let mut sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .with_context(|| format!("Нет декодера Symphonia для {}", path.display()))?;

    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut sample_buf_spec: Option<SignalSpec> = None;
    let mut sample_buf_frames: usize = 0;

    // 1 подблок ~ 512 фреймов (~11.6 мс на 44.1 кГц) — хватает для 1100+ штрихов даже на коротких треках
    const SUBBLOCK_FRAMES: u64 = 512;
    let mut blocks: Vec<SubBlock> = Vec::with_capacity(8192);
    let mut cur_peak = 0.0f32;
    let mut cur_sum_sq = 0.0f64;
    let mut cur_samples = 0u64;
    let mut cur_frames = 0u64;
    let mut total_frames = 0u64;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }

        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                if spec.rate > 0 {
                    sample_rate = spec.rate;
                }
                let needed_frames = decoded.capacity();
                let recreate = match (&sample_buf, sample_buf_spec) {
                    (Some(_), Some(prev)) => prev != spec || sample_buf_frames < needed_frames,
                    _ => true,
                };
                if recreate {
                    sample_buf = Some(SampleBuffer::<f32>::new(needed_frames as u64, spec));
                    sample_buf_spec = Some(spec);
                    sample_buf_frames = needed_frames;
                }

                let buf = sample_buf.as_mut().expect("sample_buf initialized");
                buf.copy_interleaved_ref(decoded);
                let samples = buf.samples();
                let ch = spec.channels.count().max(1);
                let frames_in_pkt = samples.len() / ch;
                total_frames += frames_in_pkt as u64;

                for frame in samples.chunks_exact(ch) {
                    for &s in frame {
                        let a = s.abs();
                        if a > cur_peak {
                            cur_peak = a;
                        }
                        let sf = s as f64;
                        cur_sum_sq += sf * sf;
                        cur_samples += 1;
                    }
                    cur_frames += 1;
                    if cur_frames >= SUBBLOCK_FRAMES {
                        blocks.push(SubBlock {
                            peak: cur_peak,
                            sum_sq: cur_sum_sq,
                            samples: cur_samples,
                        });
                        cur_peak = 0.0;
                        cur_sum_sq = 0.0;
                        cur_samples = 0;
                        cur_frames = 0;
                    }
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }

    if cur_frames > 0 && cur_samples > 0 {
        blocks.push(SubBlock {
            peak: cur_peak,
            sum_sq: cur_sum_sq,
            samples: cur_samples,
        });
    }

    if blocks.is_empty() {
        bail!("Не удалось декодировать аудиосэмплы из {}", path.display());
    }

    let duration_sec = if sample_rate > 0 {
        total_frames as f64 / sample_rate as f64
    } else {
        0.0
    };
    let bins = if target_bins == 0 {
        recommended_bins_for_duration(duration_sec)
    } else {
        target_bins.clamp(32, 4096)
    };

    let (peaks, rms) = resample_subblocks(&blocks, bins);
    Ok(Some(WaveformData {
        duration_sec,
        sample_rate,
        peaks,
        rms,
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedWaveEntry {
    file_size: u64,
    mtime_secs: u64,
    last_used_seq: u64,
    data: WaveformData,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct WaveformCache {
    version: u32,
    seq: u64,
    entries: HashMap<String, CachedWaveEntry>,
}

fn approx_entry_bytes(key: &str, data: &WaveformData) -> usize {
    let payload_b64 = ((data.peaks.len() + data.rms.len()) * 4) / 3 + 8;
    key.len() + 96 + payload_b64
}

fn file_signature(path: &Path) -> Option<(String, u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let key = path.to_string_lossy().to_ascii_lowercase();
    Some((key, size, mtime))
}

impl WaveformCache {
    pub fn load_or_default(cache_path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(cache_path) else {
            return Self {
                version: WAVE_CACHE_VERSION,
                ..Self::default()
            };
        };
        match serde_json::from_str::<Self>(&raw) {
            Ok(mut c) if c.version == WAVE_CACHE_VERSION => {
                c.evict_if_needed(WAVE_CACHE_MAX_ENTRIES, WAVE_CACHE_MAX_BYTES);
                c
            }
            _ => Self {
                version: WAVE_CACHE_VERSION,
                ..Self::default()
            },
        }
    }

    pub fn save(&self, cache_path: &Path) -> Result<()> {
        if let Some(parent) = cache_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let json = serde_json::to_string(self)?;
        let tmp = cache_path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            if std::fs::rename(&tmp, cache_path).is_err() {
                std::fs::write(cache_path, json)?;
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            std::fs::write(cache_path, json)?;
        }
        Ok(())
    }

    pub fn stats(&self) -> WaveformCacheStats {
        let approx_bytes = self
            .entries
            .iter()
            .map(|(k, v)| approx_entry_bytes(k, &v.data))
            .sum();
        WaveformCacheStats {
            entries: self.entries.len(),
            approx_bytes,
        }
    }

    pub fn clear(&mut self) -> WaveformCacheStats {
        let prev = self.stats();
        self.entries.clear();
        self.seq = 0;
        self.version = WAVE_CACHE_VERSION;
        prev
    }

    pub fn get(&mut self, audio_path: &Path) -> Option<WaveformData> {
        let (key, size, mtime) = file_signature(audio_path)?;
        let entry = self.entries.get_mut(&key)?;
        if entry.file_size != size || entry.mtime_secs != mtime {
            self.entries.remove(&key);
            return None;
        }
        self.seq = self.seq.wrapping_add(1);
        entry.last_used_seq = self.seq;
        Some(entry.data.clone())
    }

    pub fn insert(&mut self, audio_path: &Path, data: WaveformData) {
        let Some((key, size, mtime)) = file_signature(audio_path) else {
            return;
        };
        self.insert_with_sig(key, size, mtime, data);
    }

    fn insert_with_sig(&mut self, key: String, size: u64, mtime: u64, data: WaveformData) {
        self.version = WAVE_CACHE_VERSION;
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(
            key,
            CachedWaveEntry {
                file_size: size,
                mtime_secs: mtime,
                last_used_seq: self.seq,
                data,
            },
        );
        self.evict_if_needed(WAVE_CACHE_MAX_ENTRIES, WAVE_CACHE_MAX_BYTES);
    }

    fn evict_if_needed(&mut self, max_entries: usize, max_bytes: usize) {
        while self.entries.len() > 1
            && (self.entries.len() > max_entries || self.stats().approx_bytes > max_bytes)
        {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used_seq)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest_key {
                self.entries.remove(&k);
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_test_wav(path: &Path, sample_rate: u32, samples: &[i16]) {
        let num_channels = 1u16;
        let bits_per_sample = 16u16;
        let byte_rate = sample_rate * num_channels as u32 * (bits_per_sample as u32 / 8);
        let block_align = num_channels * (bits_per_sample / 8);
        let data_size = (samples.len() * 2) as u32;
        let riff_size = 36 + data_size;

        let mut f = File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&num_channels.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&bits_per_sample.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_size.to_le_bytes()).unwrap();
        for &s in samples {
            f.write_all(&s.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn base64_roundtrips_all_padding_cases() {
        for len in [0usize, 1, 2, 3, 4, 5, 17, 1100] {
            let src: Vec<u8> = (0..len).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
            let enc = serde_b64_bytes::encode(&src);
            let dec = serde_b64_bytes::decode(&enc).expect("valid base64");
            assert_eq!(dec, src);
        }
        assert!(serde_b64_bytes::decode("abc").is_none());
        assert!(serde_b64_bytes::decode("ab=c").is_none());
    }

    #[test]
    fn recommended_bins_uses_high_resolution_defaults() {
        assert_eq!(recommended_bins_for_duration(210.0), DEFAULT_WAVEFORM_BINS);
        assert!(recommended_bins_for_duration(2400.0) >= 2400);
        assert!(recommended_bins_for_duration(10_000.0) <= 4096);
    }

    #[test]
    fn computes_two_layer_waveform_slices_caches_and_cancels() {
        let dir = std::env::temp_dir().join(format!("opvs_wave_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let wav_path = dir.join("test_tone.wav");
        let cache_path = dir.join("wave_cache.json");

        // 2 секунды @ 16kHz: 1-я сек тихая (0.12), 2-я сек громкая синусоида (0.92)
        let sr = 16_000u32;
        let mut pcm = Vec::with_capacity((sr * 2) as usize);
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.12;
            pcm.push((v * i16::MAX as f32) as i16);
        }
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.92;
            pcm.push((v * i16::MAX as f32) as i16);
        }
        write_test_wav(&wav_path, sr, &pcm);

        // Проверка отмены
        let cancel_now = AtomicBool::new(true);
        assert!(compute_waveform(&wav_path, 64, &cancel_now)
            .unwrap()
            .is_none());

        // Полный расчёт
        let no_cancel = AtomicBool::new(false);
        let wf = compute_waveform(&wav_path, 64, &no_cancel)
            .unwrap()
            .expect("waveform calculated");
        assert_eq!(wf.len(), 64);
        assert!((wf.duration_sec - 2.0).abs() < 0.05);

        let bins = wf.bins();
        let quiet_avg: f32 = bins[..24].iter().map(|b| b.peak).sum::<f32>() / 24.0;
        let loud_avg: f32 = bins[40..].iter().map(|b| b.peak).sum::<f32>() / 24.0;
        assert!(
            loud_avg > quiet_avg * 4.0,
            "loud={loud_avg}, quiet={quiet_avg}"
        );
        // RMS для синусоиды ~0.707 от пика (всегда строго меньше или равен пику)
        for b in &bins[40..] {
            assert!(b.rms <= b.peak + 0.01);
            assert!(b.rms > b.peak * 0.5);
        }

        // Нарезка второй половины (как для трека из .cue)
        let second_half = wf.slice_range(1.0, 2.0, 32);
        assert_eq!(second_half.len(), 32);
        assert!(second_half[16].peak > 0.8);

        // Кэш на диске (v2 + base64 + stats + clear)
        let mut cache = WaveformCache::load_or_default(&cache_path);
        cache.insert(&wav_path, wf.clone());
        assert_eq!(cache.stats().entries, 1);
        assert!(cache.stats().approx_bytes > 100);
        cache.save(&cache_path).unwrap();

        let mut loaded = WaveformCache::load_or_default(&cache_path);
        let hit = loaded.get(&wav_path).expect("cache hit");
        assert_eq!(hit, wf);

        let cleared = loaded.clear();
        assert_eq!(cleared.entries, 1);
        assert_eq!(loaded.stats().entries, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_evicts_oldest_entries_when_byte_or_count_budget_exceeded() {
        let mut cache = WaveformCache {
            version: WAVE_CACHE_VERSION,
            ..WaveformCache::default()
        };
        let sample = WaveformData {
            duration_sec: 180.0,
            sample_rate: 44_100,
            peaks: vec![200u8; 600],
            rms: vec![120u8; 600],
        };
        for i in 0..5 {
            cache.insert_with_sig(format!("track_{i}.flac"), 100, 100, sample.clone());
        }
        // Поднимаем track_0 как недавно использованный и ограничиваем до 3 записей
        if let Some(e) = cache.entries.get_mut("track_0.flac") {
            cache.seq += 1;
            e.last_used_seq = cache.seq;
        }
        cache.evict_if_needed(3, usize::MAX);
        assert_eq!(cache.entries.len(), 3);
        assert!(cache.entries.contains_key("track_0.flac"));
        assert!(!cache.entries.contains_key("track_1.flac"));
        assert!(!cache.entries.contains_key("track_2.flac"));

        // Проверяем вытеснение по байтовому бюджету
        let one_size = approx_entry_bytes("track_0.flac", &sample);
        cache.evict_if_needed(100, one_size + 32);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries.contains_key("track_0.flac"));
    }

    #[test]
    fn renders_two_layer_rgba_waveform_with_dynamic_contrast_on_loud_master() {
        // Имитация громкого трека: пики в потолке 0.96..1.0, но RMS в куплете 0.32, в припеве 0.68
        let mut bins = Vec::with_capacity(200);
        for i in 0..200 {
            if i < 100 {
                bins.push(WaveformBin {
                    peak: 0.96,
                    rms: 0.32,
                });
            } else {
                bins.push(WaveformBin {
                    peak: 1.0,
                    rms: 0.68,
                });
            }
        }
        let w = 400u32;
        let h = 68u32;
        let rgba = render_waveform_rgba(&bins, w, h, [212, 168, 83, 105], [212, 168, 83, 255]);
        assert_eq!(rgba.len(), (w * h * 4) as usize);

        // Считаем количество плотных RMS-пикселей в левой (куплет) и правой (припев) половинах
        let mut verse_rms = 0usize;
        let mut chorus_rms = 0usize;
        let mut has_peak = false;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let a = rgba[(y * w as usize + x) * 4 + 3];
                if a == 105 {
                    has_peak = true;
                }
                if a == 255 {
                    if x < (w as usize / 2) {
                        verse_rms += 1;
                    } else {
                        chorus_rms += 1;
                    }
                }
            }
        }
        assert!(has_peak, "должны быть видны внешние Peak-штрихи");
        assert!(
            chorus_rms > verse_rms + (verse_rms / 3),
            "припев должен быть заметно плотнее куплета: chorus={chorus_rms}, verse={verse_rms}"
        );
    }
}
