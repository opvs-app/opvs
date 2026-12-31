use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use tracing::{info, warn};

use crate::dsp::{DspConfig, VoiceDsp, VOICE_FRAME_SIZE, VOICE_SAMPLE_RATE};

const MAX_PLAYBACK_BUFFER: usize = VOICE_SAMPLE_RATE as usize / 4; // макс. 250 мс буфера

#[derive(Debug, Clone, Default)]
pub struct AudioDevices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub default_input: String,
    pub default_output: String,
}

#[derive(Debug, Clone)]
pub struct CapturedVoiceFrame {
    pub samples: [f32; VOICE_FRAME_SIZE],
    pub speaking: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Общие атомики состояния между аудиопотоком WASAPI, P2P-мешем и UI/Store.
pub struct AudioShared {
    pub dsp_cfg: Mutex<DspConfig>,
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub loopback: AtomicBool,
    /// Уровень микрофона (f32::to_bits).
    pub mic_level_bits: AtomicU32,
    pub speaking: AtomicBool,
    /// До какого timestamp (мс) считаем, что говорит собеседник из P2P.
    pub remote_speaking_until_ms: AtomicU64,
    /// По-пировые буферы воспроизведения 48 кГц mono (микшируются на лету).
    pub peer_rings: Mutex<HashMap<String, VecDeque<f32>>>,
    /// Канал отправки очищенных DSP-фреймов в P2P WebRTC Mesh.
    pub tx_frames: Mutex<Option<SyncSender<CapturedVoiceFrame>>>,
}

impl Default for AudioShared {
    fn default() -> Self {
        Self {
            dsp_cfg: Mutex::new(DspConfig::default()),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            loopback: AtomicBool::new(false),
            mic_level_bits: AtomicU32::new(0.0f32.to_bits()),
            speaking: AtomicBool::new(false),
            remote_speaking_until_ms: AtomicU64::new(0),
            peer_rings: Mutex::new(HashMap::new()),
            tx_frames: Mutex::new(None),
        }
    }
}

impl AudioShared {
    pub fn set_tx_channel(&self, tx: Option<SyncSender<CapturedVoiceFrame>>) {
        *self.tx_frames.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    }

    pub fn push_playback_48k(&self, samples: &[f32]) {
        self.push_peer_audio_48k("__loopback__", samples, false);
    }

    pub fn push_peer_audio_48k(&self, peer_id: &str, samples: &[f32], speaking: bool) {
        if self.deafened.load(Ordering::Relaxed) || samples.is_empty() {
            return;
        }
        if speaking && peer_id != "__loopback__" {
            self.remote_speaking_until_ms
                .store(now_ms().saturating_add(350), Ordering::Relaxed);
        }
        let mut rings = self.peer_rings.lock().unwrap_or_else(|e| e.into_inner());
        let ring = rings
            .entry(peer_id.to_string())
            .or_insert_with(|| VecDeque::with_capacity(VOICE_FRAME_SIZE * 8));
        for &s in samples {
            if ring.len() >= MAX_PLAYBACK_BUFFER {
                ring.pop_front();
            }
            ring.push_back(s);
        }
    }

    pub fn clear_peer(&self, peer_id: &str) {
        self.peer_rings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer_id);
    }

    pub fn clear_all_playback(&self) {
        self.peer_rings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.remote_speaking_until_ms.store(0, Ordering::Relaxed);
    }

    pub fn is_remote_speaking(&self) -> bool {
        if self.deafened.load(Ordering::Relaxed) {
            return false;
        }
        let until = self.remote_speaking_until_ms.load(Ordering::Relaxed);
        until > 0 && now_ms() <= until
    }
}

pub fn list_audio_devices() -> AudioDevices {
    let host = cpal::default_host();
    let default_input = host
        .default_input_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();
    let default_output = host
        .default_output_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();

    let inputs = host
        .input_devices()
        .map(|devs| devs.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default();
    let outputs = host
        .output_devices()
        .map(|devs| devs.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default();

    AudioDevices {
        inputs,
        outputs,
        default_input,
        default_output,
    }
}

/// Управляет выделенным потоком WASAPI (безопасно решает !Send у cpal::Stream на Windows).
pub struct AudioEngineHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioEngineHandle {
    pub fn start(
        input_name: Option<String>,
        output_name: Option<String>,
        shared: Arc<AudioShared>,
    ) -> Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_cl = Arc::clone(&stop_flag);
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(String, String)>>();

        let handle = thread::Builder::new()
            .name("opvs-voice-io".into())
            .spawn(move || {
                match build_streams(input_name.as_deref(), output_name.as_deref(), shared) {
                    Ok((in_stream, out_stream, in_label, out_label)) => {
                        let _ = init_tx.send(Ok((in_label, out_label)));
                        while !stop_cl.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(25));
                        }
                        drop(in_stream);
                        drop(out_stream);
                        info!("mod-voice: WASAPI потоки остановлены и освобождены");
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| anyhow!("Не удалось запустить поток opvs-voice-io: {e}"))?;

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok((in_label, out_label))) => {
                info!(input = %in_label, output = %out_label, "mod-voice: WASAPI аудиопотоки активны");
                Ok(Self {
                    stop_flag,
                    thread: Some(handle),
                })
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Relaxed);
                bail!("Таймаут инициализации WASAPI аудиоустройств");
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioEngineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn find_input_device(host: &cpal::Host, name: Option<&str>) -> Option<cpal::Device> {
    if let Some(wanted) = name.filter(|s| !s.is_empty()) {
        if let Ok(mut devs) = host.input_devices() {
            if let Some(found) = devs.find(|d| d.name().ok().as_deref() == Some(wanted)) {
                return Some(found);
            }
        }
    }
    host.default_input_device()
}

fn find_output_device(host: &cpal::Host, name: Option<&str>) -> Option<cpal::Device> {
    if let Some(wanted) = name.filter(|s| !s.is_empty()) {
        if let Ok(mut devs) = host.output_devices() {
            if let Some(found) = devs.find(|d| d.name().ok().as_deref() == Some(wanted)) {
                return Some(found);
            }
        }
    }
    host.default_output_device()
}

fn build_streams(
    input_name: Option<&str>,
    output_name: Option<&str>,
    shared: Arc<AudioShared>,
) -> Result<(Stream, Stream, String, String)> {
    let host = cpal::default_host();

    let in_dev = find_input_device(&host, input_name)
        .ok_or_else(|| anyhow!("Микрофон (input device) не найден"))?;
    let out_dev = find_output_device(&host, output_name)
        .ok_or_else(|| anyhow!("Устройство вывода (output device) не найдено"))?;

    let in_label = in_dev.name().unwrap_or_else(|_| "Default Mic".into());
    let out_label = out_dev.name().unwrap_or_else(|_| "Default Output".into());

    let in_supported = in_dev
        .default_input_config()
        .map_err(|e| anyhow!("Ошибка конфигурации микрофона: {e}"))?;
    let out_supported = out_dev
        .default_output_config()
        .map_err(|e| anyhow!("Ошибка конфигурации динамиков: {e}"))?;

    let in_fmt = in_supported.sample_format();
    let in_cfg: StreamConfig = in_supported.into();
    let out_fmt = out_supported.sample_format();
    let out_cfg: StreamConfig = out_supported.into();

    let in_stream = build_input_stream(&in_dev, &in_cfg, in_fmt, Arc::clone(&shared))?;
    let out_stream = build_output_stream(&out_dev, &out_cfg, out_fmt, shared)?;

    in_stream
        .play()
        .map_err(|e| anyhow!("Не удалось запустить захват микрофона: {e}"))?;
    out_stream
        .play()
        .map_err(|e| anyhow!("Не удалось запустить вывод звука: {e}"))?;

    Ok((in_stream, out_stream, in_label, out_label))
}

struct InputProcessor {
    in_rate: u32,
    channels: usize,
    shared: Arc<AudioShared>,
    cached_dsp_cfg: DspConfig,
    dsp: VoiceDsp,
    accum_48k: Vec<f32>,
}

impl InputProcessor {
    fn new(in_rate: u32, channels: usize, shared: Arc<AudioShared>) -> Self {
        let cached_dsp_cfg = *shared.dsp_cfg.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            in_rate,
            channels: channels.max(1),
            shared,
            cached_dsp_cfg,
            dsp: VoiceDsp::new(),
            accum_48k: Vec::with_capacity(VOICE_FRAME_SIZE * 4),
        }
    }

    fn feed_interleaved_f32(&mut self, samples: &[f32]) {
        if self.shared.muted.load(Ordering::Relaxed) {
            self.shared
                .mic_level_bits
                .store(0.0f32.to_bits(), Ordering::Relaxed);
            self.shared.speaking.store(false, Ordering::Relaxed);
            return;
        }

        // Сводим каналы в моно
        let frames = samples.len() / self.channels;
        let mut mono = Vec::with_capacity(frames);
        for chunk in samples.chunks_exact(self.channels) {
            let sum: f32 = chunk.iter().copied().sum();
            mono.push(sum / (self.channels as f32));
        }

        // Приводим к 48 кГц для RNNoise + Opus
        if self.in_rate == VOICE_SAMPLE_RATE {
            self.accum_48k.extend_from_slice(&mono);
        } else {
            let resampled = resample_linear(&mono, self.in_rate, VOICE_SAMPLE_RATE);
            self.accum_48k.extend_from_slice(&resampled);
        }

        if let Ok(guard) = self.shared.dsp_cfg.try_lock() {
            self.cached_dsp_cfg = *guard;
        }
        let cfg = self.cached_dsp_cfg;
        let loopback = self.shared.loopback.load(Ordering::Relaxed);

        while self.accum_48k.len() >= VOICE_FRAME_SIZE {
            let mut in_frame = [0.0f32; VOICE_FRAME_SIZE];
            in_frame.copy_from_slice(&self.accum_48k[..VOICE_FRAME_SIZE]);
            self.accum_48k.drain(..VOICE_FRAME_SIZE);

            let mut out_frame = [0.0f32; VOICE_FRAME_SIZE];
            let metrics = self.dsp.process_frame(&in_frame, &mut out_frame, &cfg);

            self.shared
                .mic_level_bits
                .store(metrics.level.to_bits(), Ordering::Relaxed);
            self.shared
                .speaking
                .store(metrics.speaking, Ordering::Relaxed);

            if loopback {
                self.shared.push_playback_48k(&out_frame);
            }
            if metrics.gate_open || metrics.speaking {
                if let Ok(guard) = self.shared.tx_frames.try_lock() {
                    if let Some(tx) = guard.as_ref() {
                        let _ = tx.try_send(CapturedVoiceFrame {
                            samples: out_frame,
                            speaking: metrics.speaking,
                        });
                    }
                }
            }
        }
    }
}

fn build_input_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    shared: Arc<AudioShared>,
) -> Result<Stream> {
    let mut proc = InputProcessor::new(cfg.sample_rate.0, cfg.channels as usize, shared);
    let err_fn = |err| warn!("mod-voice input error: {err}");

    let stream = match fmt {
        SampleFormat::F32 => dev.build_input_stream(
            cfg,
            move |data: &[f32], _| proc.feed_interleaved_f32(data),
            err_fn,
            None,
        ),
        SampleFormat::I16 => dev.build_input_stream(
            cfg,
            move |data: &[i16], _| {
                let f: Vec<f32> = data.iter().map(|&s| (s as f32) / 32768.0).collect();
                proc.feed_interleaved_f32(&f);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => dev.build_input_stream(
            cfg,
            move |data: &[u16], _| {
                let f: Vec<f32> = data
                    .iter()
                    .map(|&s| ((s as f32) - 32768.0) / 32768.0)
                    .collect();
                proc.feed_interleaved_f32(&f);
            },
            err_fn,
            None,
        ),
        SampleFormat::I32 => dev.build_input_stream(
            cfg,
            move |data: &[i32], _| {
                let f: Vec<f32> = data.iter().map(|&s| (s as f32) / 2_147_483_648.0).collect();
                proc.feed_interleaved_f32(&f);
            },
            err_fn,
            None,
        ),
        other => bail!("Неподдерживаемый формат микрофона: {other:?}"),
    }
    .map_err(|e| anyhow!("Не удалось создать input stream: {e}"))?;

    Ok(stream)
}

fn pull_output_mono(shared: &AudioShared, out_frames: usize, out_rate: u32) -> Vec<f32> {
    if shared.deafened.load(Ordering::Relaxed) || out_frames == 0 {
        return vec![0.0; out_frames];
    }
    let need_48k = if out_rate == VOICE_SAMPLE_RATE {
        out_frames
    } else {
        ((out_frames as u64 * VOICE_SAMPLE_RATE as u64) / out_rate.max(1) as u64).max(1) as usize
    };

    let mut raw = Vec::with_capacity(need_48k);
    {
        let Ok(mut rings) = shared.peer_rings.try_lock() else {
            return vec![0.0; out_frames];
        };
        for _ in 0..need_48k {
            let mut sum = 0.0f32;
            let mut active = 0u32;
            for ring in rings.values_mut() {
                if let Some(s) = ring.pop_front() {
                    sum += s;
                    active += 1;
                }
            }
            let mixed = if active > 1 {
                sum.tanh().clamp(-0.98, 0.98)
            } else {
                sum.clamp(-0.98, 0.98)
            };
            raw.push(mixed);
        }
        rings.retain(|_, q| !q.is_empty());
    }

    if out_rate == VOICE_SAMPLE_RATE {
        raw
    } else {
        let mut res = resample_linear(&raw, VOICE_SAMPLE_RATE, out_rate);
        res.resize(out_frames, 0.0);
        res
    }
}

fn build_output_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    shared: Arc<AudioShared>,
) -> Result<Stream> {
    let channels = (cfg.channels as usize).max(1);
    let out_rate = cfg.sample_rate.0;
    let err_fn = |err| warn!("mod-voice output error: {err}");

    let stream = match fmt {
        SampleFormat::F32 => dev.build_output_stream(
            cfg,
            move |data: &mut [f32], _| {
                let mono = pull_output_mono(&shared, data.len() / channels, out_rate);
                for (frame, &m) in data.chunks_exact_mut(channels).zip(mono.iter()) {
                    for ch in frame {
                        *ch = m;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => dev.build_output_stream(
            cfg,
            move |data: &mut [i16], _| {
                let mono = pull_output_mono(&shared, data.len() / channels, out_rate);
                for (frame, &m) in data.chunks_exact_mut(channels).zip(mono.iter()) {
                    let s = (m.clamp(-1.0, 1.0) * 32767.0) as i16;
                    for ch in frame {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => dev.build_output_stream(
            cfg,
            move |data: &mut [u16], _| {
                let mono = pull_output_mono(&shared, data.len() / channels, out_rate);
                for (frame, &m) in data.chunks_exact_mut(channels).zip(mono.iter()) {
                    let s = ((m.clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16;
                    for ch in frame {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I32 => dev.build_output_stream(
            cfg,
            move |data: &mut [i32], _| {
                let mono = pull_output_mono(&shared, data.len() / channels, out_rate);
                for (frame, &m) in data.chunks_exact_mut(channels).zip(mono.iter()) {
                    let s = (m.clamp(-1.0, 1.0) * 2_147_483_647.0) as i32;
                    for ch in frame {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        other => bail!("Неподдерживаемый формат вывода: {other:?}"),
    }
    .map_err(|e| anyhow!("Не удалось создать output stream: {e}"))?;

    Ok(stream)
}

/// Линейный ресемплер (44.1 / 48 / 96 кГц -> 48 кГц и обратно).
pub fn resample_linear(input: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
    if input.is_empty() || in_rate == 0 || out_rate == 0 {
        return Vec::new();
    }
    if in_rate == out_rate {
        return input.to_vec();
    }
    let ratio = (in_rate as f64) / (out_rate as f64);
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * ratio;
        let idx = (pos.floor() as usize).min(input.len() - 1);
        let frac = (pos - (idx as f64)) as f32;
        let a = input[idx];
        let b = input[(idx + 1).min(input.len() - 1)];
        out.push(a + (b - a) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_44100_to_48000_preserves_length_ratio() {
        let input = vec![0.5f32; 441]; // 10 мс при 44.1 кГц
        let out = resample_linear(&input, 44_100, 48_000);
        assert_eq!(out.len(), 480); // 10 мс при 48 кГц
        assert!((out[240] - 0.5).abs() < 1e-4);
    }
}
