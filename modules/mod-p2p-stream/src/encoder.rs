use std::io::{ErrorKind, Read};
use std::net::{Shutdown, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use opvs_player::{find_libmpv_dll, MpvInstance};
use tracing::{info, warn};

use crate::packet::{extract_ts_pcr_ms, PacketKind, StreamPacket, TsChunker, FLAG_EOF};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeMode {
    /// Видео + одна выбранная аудиодорожка в одном MPEG-TS.
    Muxed { audio_track_id: Option<i64> },
    /// Только видео (`aid=no`) — база для режима мульти-озвучки.
    VideoOnly,
    /// Только одна аудиодорожка (`vid=no`, `aid=K`) — on-demand для гостя.
    AudioOnly { audio_track_id: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecPref {
    /// Основной режим: HEVC 10-bit / HDR (NVENC) -> фолбэк H.264 (NVENC) -> CPU x264.
    AutoHevc10Bit,
    /// Режим совместимости: H.264 8-bit (NVENC) -> CPU x264.
    CompatH264,
    /// Принудительно CPU `libx264` (ultrafast / zerolatency).
    CpuX264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveCodec {
    HevcNvenc10Bit,
    H264Nvenc,
    Libx264,
    AudioOnly,
}

impl ActiveCodec {
    pub fn label(self) -> &'static str {
        match self {
            Self::HevcNvenc10Bit => "NVENC HEVC 10-bit",
            Self::H264Nvenc => "NVENC H.264",
            Self::Libx264 => "CPU x264",
            Self::AudioOnly => "AAC Audio",
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodeConfig {
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    /// Максимальная высота кадра (0 = без даунскейла, например 2160 / 1080 / 720).
    pub max_height: u32,
    pub start_sec: f64,
    pub mode: EncodeMode,
    pub codec_pref: VideoCodecPref,
    /// Удерживать реальную скорость 1.0x по MPEG-TS PCR (true для живого стрима, false для быстрых тестов).
    pub realtime_pacing: bool,
}

impl Default for EncodeConfig {
    fn default() -> Self {
        Self {
            video_bitrate_kbps: 6000,
            audio_bitrate_kbps: 192,
            max_height: 0,
            start_sec: 0.0,
            mode: EncodeMode::Muxed {
                audio_track_id: None,
            },
            codec_pref: VideoCodecPref::AutoHevc10Bit,
            realtime_pacing: true,
        }
    }
}

pub struct StreamEncoder {
    active_codec: ActiveCodec,
    stop_flag: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    mpv_running: Arc<AtomicBool>,
    tcp_running: Arc<AtomicBool>,
    bytes_encoded: Arc<AtomicU64>,
    packets_emitted: Arc<AtomicU64>,
    tcp_thread: Option<JoinHandle<()>>,
    mpv_thread: Option<JoinHandle<()>>,
}

impl StreamEncoder {
    /// Запускает headless-кодирование через встроенную `libmpv-2.dll` (без внешних ffmpeg.exe).
    pub fn start(media_path: &Path, cfg: EncodeConfig) -> Result<(Self, Receiver<StreamPacket>)> {
        if !media_path.exists() {
            bail!("Медиафайл не найден: {}", media_path.display());
        }
        let dll_path =
            find_libmpv_dll().context("Не найдена libmpv-2.dll (проверь папку assets/)")?;

        if matches!(cfg.mode, EncodeMode::AudioOnly { .. }) {
            let (enc, rx) =
                Self::start_with_codec(&dll_path, media_path, &cfg, ActiveCodec::AudioOnly)?;
            enc.wait_startup(Duration::from_secs(3));
            if enc.packets_emitted() == 0 && !enc.is_running() {
                bail!("AudioOnly кодировщик libmpv завершился без данных");
            }
            return Ok((enc, rx));
        }

        let candidates: &[ActiveCodec] = match cfg.codec_pref {
            VideoCodecPref::AutoHevc10Bit => &[
                ActiveCodec::HevcNvenc10Bit,
                ActiveCodec::H264Nvenc,
                ActiveCodec::Libx264,
            ],
            VideoCodecPref::CompatH264 => &[ActiveCodec::H264Nvenc, ActiveCodec::Libx264],
            VideoCodecPref::CpuX264 => &[ActiveCodec::Libx264],
        };

        let mut last_tried = ActiveCodec::Libx264;
        for (idx, &codec) in candidates.iter().enumerate() {
            last_tried = codec;
            let (mut enc, rx) = Self::start_with_codec(&dll_path, media_path, &cfg, codec)?;
            enc.wait_startup(Duration::from_secs(3));

            if enc.packets_emitted() > 0 {
                info!(
                    codec = enc.active_codec.label(),
                    packets = enc.packets_emitted(),
                    "mod-p2p-stream: кодировщик libmpv успешно стартовал"
                );
                return Ok((enc, rx));
            }

            let has_next = idx + 1 < candidates.len();
            if has_next {
                warn!(
                    failed = codec.label(),
                    next = candidates[idx + 1].label(),
                    "mod-p2p-stream: кодек не выдал поток — пробую следующий фолбэк"
                );
            }
            enc.stop();
            drop(rx);
        }

        bail!(
            "Кодировщик libmpv (последний: {}) не выдал MPEG-TS поток",
            last_tried.label()
        );
    }

    fn wait_startup(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.packets_emitted() > 0 {
                return;
            }
            let mpv_alive = self.mpv_running.load(Ordering::Relaxed);
            let tcp_alive = self.tcp_running.load(Ordering::Relaxed);
            if !mpv_alive && (!tcp_alive || self.bytes_encoded() == 0) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn start_with_codec(
        dll_path: &Path,
        media_path: &Path,
        cfg: &EncodeConfig,
        codec: ActiveCodec,
    ) -> Result<(Self, Receiver<StreamPacket>)> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .context("Не удалось открыть loopback-сокет для MPEG-TS")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let (tx, rx) = mpsc::sync_channel::<StreamPacket>(64);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let mpv_running = Arc::new(AtomicBool::new(true));
        let tcp_running = Arc::new(AtomicBool::new(true));
        let bytes_encoded = Arc::new(AtomicU64::new(0));
        let packets_emitted = Arc::new(AtomicU64::new(0));

        let (kind, track_id) = match cfg.mode {
            EncodeMode::Muxed { audio_track_id } => (
                PacketKind::MuxedTs,
                audio_track_id.unwrap_or(0).max(0) as u16,
            ),
            EncodeMode::VideoOnly => (PacketKind::VideoTs, 0),
            EncodeMode::AudioOnly { audio_track_id } => {
                (PacketKind::AudioTs, audio_track_id.max(0) as u16)
            }
        };

        let tcp_stop = Arc::clone(&stop_flag);
        let tcp_paused = Arc::clone(&paused);
        let tcp_mpv_alive = Arc::clone(&mpv_running);
        let tcp_alive = Arc::clone(&tcp_running);
        let tcp_bytes = Arc::clone(&bytes_encoded);
        let tcp_pkts = Arc::clone(&packets_emitted);
        let realtime_pacing = cfg.realtime_pacing;
        let tcp_thread = thread::Builder::new()
            .name("opvs-stream-ts-rx".into())
            .spawn(move || {
                run_tcp_reader(
                    listener,
                    tx,
                    kind,
                    track_id,
                    realtime_pacing,
                    tcp_stop,
                    tcp_paused,
                    tcp_mpv_alive,
                    tcp_bytes,
                    tcp_pkts,
                );
                tcp_alive.store(false, Ordering::SeqCst);
            })
            .context("Не удалось запустить поток чтения MPEG-TS")?;

        let dll_owned = dll_path.to_path_buf();
        let media_owned = media_path.to_path_buf();
        let cfg_owned = cfg.clone();
        let mpv_stop = Arc::clone(&stop_flag);
        let mpv_alive = Arc::clone(&mpv_running);
        let mpv_bytes = Arc::clone(&bytes_encoded);

        let mpv_thread = thread::Builder::new()
            .name("opvs-stream-mpv-enc".into())
            .spawn(move || {
                if let Err(err) = run_mpv_encoder(
                    &dll_owned,
                    &media_owned,
                    port,
                    &cfg_owned,
                    codec,
                    &mpv_stop,
                    &mpv_bytes,
                ) {
                    warn!(
                        codec = codec.label(),
                        "mod-p2p-stream: ошибка libmpv-кодировщика: {err}"
                    );
                }
                mpv_alive.store(false, Ordering::SeqCst);
            })
            .context("Не удалось запустить поток libmpv-кодировщика")?;

        Ok((
            Self {
                active_codec: codec,
                stop_flag,
                paused,
                mpv_running,
                tcp_running,
                bytes_encoded,
                packets_emitted,
                tcp_thread: Some(tcp_thread),
                mpv_thread: Some(mpv_thread),
            },
            rx,
        ))
    }

    pub fn active_codec(&self) -> ActiveCodec {
        self.active_codec
    }

    pub fn bytes_encoded(&self) -> u64 {
        self.bytes_encoded.load(Ordering::Relaxed)
    }

    pub fn packets_emitted(&self) -> u64 {
        self.packets_emitted.load(Ordering::Relaxed)
    }

    pub fn is_running(&self) -> bool {
        self.mpv_running.load(Ordering::Relaxed) || self.tcp_running.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn stop(&mut self) {
        self.paused.store(false, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        // Сначала ждём tcp_thread (сливает хвост до 150 мс, разблокируя libmpv, и закрывает сокет)
        if let Some(h) = self.tcp_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.mpv_thread.take() {
            let _ = h.join();
        }
        self.mpv_running.store(false, Ordering::SeqCst);
        self.tcp_running.store(false, Ordering::SeqCst);
    }
}

impl Drop for StreamEncoder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_mpv_encode_options(
    port: u16,
    cfg: &EncodeConfig,
    codec: ActiveCodec,
) -> Vec<(String, String)> {
    let mut opts = vec![
        ("terminal".into(), "no".into()),
        ("osc".into(), "no".into()),
        ("osd-level".into(), "0".into()),
        ("hwdec".into(), "no".into()),
        ("keep-open".into(), "no".into()),
        ("audio-display".into(), "no".into()),
        ("sub".into(), "no".into()),
        ("hr-seek".into(), "yes".into()),
        ("hr-seek-framedrop".into(), "yes".into()),
        ("o".into(), format!("tcp://127.0.0.1:{port}")),
        ("of".into(), "mpegts".into()),
        (
            "ofopts".into(),
            "flush_packets=1,mpegts_flags=resend_headers".into(),
        ),
    ];

    if cfg.start_sec.is_finite() && cfg.start_sec > 0.05 {
        opts.push(("start".into(), format!("+{:.3}", cfg.start_sec)));
    }

    let a_bps = cfg.audio_bitrate_kbps.clamp(64, 512) * 1000;
    let v_bps = cfg.video_bitrate_kbps.clamp(500, 35_000) * 1000;
    let v_buf = (v_bps / 4).max(250_000);

    match cfg.mode {
        EncodeMode::AudioOnly { audio_track_id } => {
            opts.push(("vid".into(), "no".into()));
            opts.push(("aid".into(), audio_track_id.max(1).to_string()));
            opts.push(("oac".into(), "aac".into()));
            opts.push(("oacopts".into(), format!("b={a_bps}")));
        }
        EncodeMode::VideoOnly | EncodeMode::Muxed { .. } => {
            let pix_fmt = match codec {
                ActiveCodec::HevcNvenc10Bit => "p010le",
                ActiveCodec::H264Nvenc | ActiveCodec::Libx264 | ActiveCodec::AudioOnly => "yuv420p",
            };

            let vf = if cfg.max_height > 0 {
                let h = (cfg.max_height / 2) * 2;
                format!("lavfi=[scale=w=-2:h=trunc(min(ih\\,{h})/2)*2,format={pix_fmt}]")
            } else {
                format!("lavfi=[format={pix_fmt}]")
            };
            opts.push(("vf".into(), vf));

            match codec {
                ActiveCodec::HevcNvenc10Bit => {
                    opts.push(("ovc".into(), "hevc_nvenc".into()));
                    opts.push((
                        "ovcopts".into(),
                        format!(
                            "preset=p2,tune=ull,rc=vbr,b={v_bps},maxrate={v_bps},bufsize={v_buf},bf=0,g=24,profile=main10,zerolatency=1"
                        ),
                    ));
                }
                ActiveCodec::H264Nvenc => {
                    opts.push(("ovc".into(), "h264_nvenc".into()));
                    opts.push((
                        "ovcopts".into(),
                        format!(
                            "preset=p2,tune=ull,rc=vbr,b={v_bps},maxrate={v_bps},bufsize={v_buf},bf=0,g=24,zerolatency=1"
                        ),
                    ));
                }
                ActiveCodec::Libx264 | ActiveCodec::AudioOnly => {
                    opts.push(("ovc".into(), "libx264".into()));
                    opts.push((
                        "ovcopts".into(),
                        format!(
                            "preset=ultrafast,tune=zerolatency,b={v_bps},maxrate={v_bps},bufsize={v_buf},bf=0,g=24"
                        ),
                    ));
                }
            }

            match cfg.mode {
                EncodeMode::VideoOnly => {
                    opts.push(("aid".into(), "no".into()));
                }
                EncodeMode::Muxed { audio_track_id } => {
                    if let Some(aid) = audio_track_id.filter(|id| *id > 0) {
                        opts.push(("aid".into(), aid.to_string()));
                    }
                    opts.push(("oac".into(), "aac".into()));
                    opts.push(("oacopts".into(), format!("b={a_bps}")));
                }
                EncodeMode::AudioOnly { .. } => {}
            }
        }
    }

    opts
}

fn run_mpv_encoder(
    dll_path: &Path,
    media_path: &Path,
    port: u16,
    cfg: &EncodeConfig,
    codec: ActiveCodec,
    stop_flag: &Arc<AtomicBool>,
    bytes_encoded: &Arc<AtomicU64>,
) -> Result<()> {
    let owned_opts = build_mpv_encode_options(port, cfg, codec);
    let ref_opts: Vec<(&str, &str)> = owned_opts
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let mpv = MpvInstance::new_with_options(dll_path, &ref_opts)?;
    let path_str = media_path.to_string_lossy();
    mpv.command(&["loadfile", &path_str, "replace"])?;

    let started = Instant::now();
    let mut saw_active = false;

    while !stop_flag.load(Ordering::Relaxed) {
        let idle = mpv.get_property_flag("idle-active").unwrap_or(false);
        let eof = mpv.get_property_flag("eof-reached").unwrap_or(false);
        let has_bytes = bytes_encoded.load(Ordering::Relaxed) > 0;

        if !idle || has_bytes {
            saw_active = true;
        }

        if saw_active && (eof || idle) {
            thread::sleep(Duration::from_millis(20));
            break;
        }

        if !saw_active && started.elapsed() > Duration::from_millis(2500) {
            break;
        }

        thread::sleep(Duration::from_millis(10));
    }

    // Явная команда quit позволяет libmpv чисто завершить NVENC/muxer без подвисания
    let _ = mpv.command(&["quit"]);
    drop(mpv);
    Ok(())
}

fn send_packet_interruptible(
    tx: &SyncSender<StreamPacket>,
    pkt: StreamPacket,
    stop_flag: &Arc<AtomicBool>,
) -> bool {
    let mut cur = pkt;
    loop {
        if stop_flag.load(Ordering::Relaxed) {
            return false;
        }
        match tx.try_send(cur) {
            Ok(()) => return true,
            Err(TrySendError::Full(returned)) => {
                cur = returned;
                thread::sleep(Duration::from_millis(3));
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tcp_reader(
    listener: TcpListener,
    tx: SyncSender<StreamPacket>,
    kind: PacketKind,
    track_id: u16,
    realtime_pacing: bool,
    stop_flag: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    mpv_running: Arc<AtomicBool>,
    bytes_encoded: Arc<AtomicU64>,
    packets_emitted: Arc<AtomicU64>,
) {
    let accept_deadline = Instant::now() + Duration::from_secs(4);
    let stream = loop {
        if stop_flag.load(Ordering::Relaxed)
            || !mpv_running.load(Ordering::Relaxed)
            || Instant::now() >= accept_deadline
        {
            return;
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    };

    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));

    let mut stream = stream;
    let mut buf = [0u8; 16 * 1024];
    let mut chunker = TsChunker::new();
    let mut seq: u32 = 0;
    let mut first_pcr_ms: Option<u64> = None;
    let mut pace_wall_start = Instant::now();
    let mut paused_total_ms: u64 = 0;
    // 120 мс опережения — минимальный буфер до гостя без просадок подачи
    const PACE_LEAD_MS: u64 = 120;

    let mut aborted = false;
    while !stop_flag.load(Ordering::Relaxed) {
        if paused.load(Ordering::Relaxed) {
            let pause_started = Instant::now();
            while paused.load(Ordering::Relaxed) && !stop_flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
            paused_total_ms =
                paused_total_ms.saturating_add(pause_started.elapsed().as_millis() as u64);
            continue;
        }

        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                bytes_encoded.fetch_add(n as u64, Ordering::Relaxed);
                for chunk in chunker.push_bytes(&buf[..n]) {
                    if stop_flag.load(Ordering::Relaxed) {
                        aborted = true;
                        break;
                    }
                    if realtime_pacing {
                        if let Some(pcr_ms) = extract_ts_pcr_ms(&chunk) {
                            match first_pcr_ms {
                                None => {
                                    first_pcr_ms = Some(pcr_ms);
                                    pace_wall_start = Instant::now();
                                    paused_total_ms = 0;
                                }
                                Some(base) if pcr_ms < base => {
                                    // Сброс опоры при скачке/переполнении PCR
                                    first_pcr_ms = Some(pcr_ms);
                                    pace_wall_start = Instant::now();
                                    paused_total_ms = 0;
                                }
                                Some(base) => {
                                    let media_ms = pcr_ms - base;
                                    let wall_ms = (pace_wall_start.elapsed().as_millis() as u64)
                                        .saturating_sub(paused_total_ms);
                                    if media_ms > wall_ms + PACE_LEAD_MS {
                                        let wait_ms = (media_ms - wall_ms - PACE_LEAD_MS).min(250);
                                        let mut waited = 0u64;
                                        while waited < wait_ms
                                            && !stop_flag.load(Ordering::Relaxed)
                                            && !paused.load(Ordering::Relaxed)
                                        {
                                            let step = (wait_ms - waited).min(5);
                                            thread::sleep(Duration::from_millis(step));
                                            waited += step;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    seq = seq.wrapping_add(1);
                    let pkt = StreamPacket {
                        kind,
                        track_id,
                        hop: 0,
                        flags: 0,
                        seq,
                        payload: chunk,
                    };
                    if !send_packet_interruptible(&tx, pkt, &stop_flag) {
                        aborted = true;
                        break;
                    }
                    packets_emitted.fetch_add(1, Ordering::Relaxed);
                }
                if aborted {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
    }

    if stop_flag.load(Ordering::Relaxed) {
        // Короткий слив хвоста до 150 мс, пока libmpv обрабатывает quit, чтобы не блокировать avio_write
        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
        let drain_until = Instant::now() + Duration::from_millis(150);
        while Instant::now() < drain_until {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue
                }
                Err(_) => break,
            }
        }
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    if packets_emitted.load(Ordering::Relaxed) > 0 {
        let _ = tx.try_send(StreamPacket {
            kind,
            track_id,
            hop: 0,
            flags: FLAG_EOF,
            seq: seq.wrapping_add(1),
            payload: Bytes::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{TS_PACKET_SIZE, TS_SYNC_BYTE};
    use std::fs::File;
    use std::io::Write;

    fn write_synthetic_y4m(path: &Path, width: usize, height: usize, frames: usize) -> Result<()> {
        let mut f = File::create(path)?;
        writeln!(f, "YUV4MPEG2 W{width} H{height} F30:1 Ip A1:1 C420jpeg")?;
        let y_len = width * height;
        let uv_len = (width / 2) * (height / 2);
        let mut y_plane = vec![0u8; y_len];
        let u_plane = vec![128u8; uv_len];
        let v_plane = vec![128u8; uv_len];

        for frame_idx in 0..frames {
            writeln!(f, "FRAME")?;
            let luma = 40u8.wrapping_add((frame_idx * 9) as u8);
            y_plane.fill(luma);
            f.write_all(&y_plane)?;
            f.write_all(&u_plane)?;
            f.write_all(&v_plane)?;
        }
        f.flush()?;
        Ok(())
    }

    fn run_encode_smoke(temp_name: &str, pref: VideoCodecPref) -> (ActiveCodec, usize, usize) {
        assert!(
            find_libmpv_dll().is_some(),
            "libmpv-2.dll не найдена — проверь assets/libmpv-2.dll"
        );

        let temp_y4m = std::env::temp_dir().join(temp_name);
        write_synthetic_y4m(&temp_y4m, 640, 360, 24).unwrap();

        let cfg = EncodeConfig {
            video_bitrate_kbps: 2500,
            max_height: 360,
            mode: EncodeMode::VideoOnly,
            codec_pref: pref,
            realtime_pacing: false,
            ..EncodeConfig::default()
        };

        let (mut encoder, rx) = StreamEncoder::start(&temp_y4m, cfg).unwrap();
        let active = encoder.active_codec();

        let mut received_packets = 0usize;
        let mut total_ts_bytes = 0usize;
        let deadline = Instant::now() + Duration::from_secs(6);

        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(150)) {
                Ok(pkt) => {
                    if (pkt.flags & FLAG_EOF) != 0 {
                        break;
                    }
                    assert_eq!(pkt.kind, PacketKind::VideoTs);
                    assert_eq!(pkt.payload.len() % TS_PACKET_SIZE, 0);
                    assert_eq!(pkt.payload[0], TS_SYNC_BYTE);
                    received_packets += 1;
                    total_ts_bytes += pkt.payload.len();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !encoder.is_running() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        encoder.stop();
        let _ = std::fs::remove_file(&temp_y4m);
        (active, received_packets, total_ts_bytes)
    }

    #[test]
    fn build_options_enables_low_latency_hr_seek_and_fast_gop() {
        let cfg = EncodeConfig {
            start_sec: 125.456,
            mode: EncodeMode::VideoOnly,
            ..EncodeConfig::default()
        };
        let opts = build_mpv_encode_options(12345, &cfg, ActiveCodec::HevcNvenc10Bit);
        assert!(opts.iter().any(|(k, v)| k == "hr-seek" && v == "yes"));
        assert!(opts.iter().any(|(k, v)| k == "start" && v == "+125.456"));
        assert!(opts
            .iter()
            .any(|(k, v)| k == "ofopts" && v.contains("flush_packets=1")));
        assert!(opts
            .iter()
            .any(|(k, v)| k == "ovcopts" && v.contains("preset=p2") && v.contains("g=24")));
    }

    #[test]
    fn headless_libmpv_encodes_hevc_10bit_into_aligned_mpegts() {
        let (codec, packets, bytes) =
            run_encode_smoke("opvs_hevc10_step3a_test.y4m", VideoCodecPref::AutoHevc10Bit);
        println!(
            "Step 3a HEVC 10-bit OK: codec={}, packets={}, ts_bytes={}",
            codec.label(),
            packets,
            bytes
        );
        assert!(packets > 0, "HEVC 10-bit кодировщик не выдал TS-пакетов");
        assert!(bytes >= TS_PACKET_SIZE * 4);
    }

    #[test]
    fn headless_libmpv_encodes_h264_compat_into_aligned_mpegts() {
        let (codec, packets, bytes) =
            run_encode_smoke("opvs_h264_step3a_test.y4m", VideoCodecPref::CompatH264);
        println!(
            "Step 3a H.264 Compat OK: codec={}, packets={}, ts_bytes={}",
            codec.label(),
            packets,
            bytes
        );
        assert!(packets > 0, "H.264 кодировщик не выдал TS-пакетов");
        assert!(bytes >= TS_PACKET_SIZE * 4);
    }

    #[test]
    fn stop_interrupts_active_paced_encoder_promptly() {
        assert!(find_libmpv_dll().is_some());
        let temp_y4m = std::env::temp_dir().join("opvs_stop_midstream_test.y4m");
        // 300 кадров = 10 секунд при 30 fps; остановим принудительно на 0.35с
        write_synthetic_y4m(&temp_y4m, 640, 360, 300).unwrap();

        let cfg = EncodeConfig {
            video_bitrate_kbps: 2500,
            max_height: 360,
            mode: EncodeMode::VideoOnly,
            codec_pref: VideoCodecPref::AutoHevc10Bit,
            realtime_pacing: true,
            ..EncodeConfig::default()
        };

        let (mut encoder, rx) = StreamEncoder::start(&temp_y4m, cfg).unwrap();
        let _ = rx.recv_timeout(Duration::from_secs(2));
        thread::sleep(Duration::from_millis(250));

        let t0 = Instant::now();
        encoder.stop();
        let elapsed = t0.elapsed();
        let _ = std::fs::remove_file(&temp_y4m);

        println!("Step 3c mid-stream stop OK: elapsed={:?}", elapsed);
        assert!(
            elapsed < Duration::from_secs(3),
            "StreamEncoder::stop() завис при остановке активного потока: {:?}",
            elapsed
        );
    }
}
