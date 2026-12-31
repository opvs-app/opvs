pub mod encoder;
pub mod mesh;
pub mod packet;
pub mod sink;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use opvs_core::{EventBus, ModuleMeta, OpvsModule};
use tracing::info;

pub use encoder::{ActiveCodec, EncodeConfig, EncodeMode, StreamEncoder, VideoCodecPref};
pub use mesh::{
    HostStreamParams, MeshRole, OutgoingStreamSignal, StreamEvent, StreamMesh, DEFAULT_HOST_FANOUT,
};
pub use packet::{
    extract_ts_pcr_ms, PacketKind, RemoteAudioTrack, StreamControl, StreamPacket, TsChunker,
    FLAG_DISCONTINUITY, FLAG_EOF, MAX_TS_CHUNK_BYTES, TS_PACKET_SIZE, TS_SYNC_BYTE,
};
pub use sink::LoopbackSink;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum P2pQualityPreset {
    Source,
    #[default]
    P1080,
    P720,
    P480,
}

impl P2pQualityPreset {
    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "source" => Self::Source,
            "720p" => Self::P720,
            "480p" => Self::P480,
            _ => Self::P1080,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
        }
    }

    pub fn video_bitrate_kbps(self) -> u32 {
        match self {
            Self::Source => 16_000,
            Self::P1080 => 6_000,
            Self::P720 => 2_500,
            Self::P480 => 1_200,
        }
    }

    pub fn max_height(self) -> u32 {
        match self {
            Self::Source => 0,
            Self::P1080 => 1080,
            Self::P720 => 720,
            Self::P480 => 480,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "Source • 16 Мбит/с",
            Self::P1080 => "1080p • 6 Мбит/с",
            Self::P720 => "720p • 2.5 Мбит/с",
            Self::P480 => "480p • 1.2 Мбит/с",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamSnapshot {
    pub enabled: bool,
    pub broadcasting: bool,
    pub watching_remote: bool,
    pub codec_label: String,
    pub bitrate_kbps: u32,
    pub quality: P2pQualityPreset,
    pub viewers: usize,
}

struct StreamInner {
    enabled: bool,
    broadcasting: bool,
    watching_remote: bool,
    codec_label: String,
    quality: P2pQualityPreset,
    viewers: usize,
}

#[derive(Clone)]
pub struct StreamStore {
    inner: Arc<Mutex<StreamInner>>,
}

impl Default for StreamStore {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(StreamInner {
                enabled: false,
                broadcasting: false,
                watching_remote: false,
                codec_label: String::new(),
                quality: P2pQualityPreset::default(),
                viewers: 0,
            })),
        }
    }

    pub fn set_active(&self, enabled: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.enabled = enabled;
        if !enabled {
            inner.broadcasting = false;
            inner.watching_remote = false;
            inner.viewers = 0;
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).enabled
    }

    pub fn quality(&self) -> P2pQualityPreset {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).quality
    }

    pub fn set_quality(&self, preset: P2pQualityPreset) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).quality = preset;
    }

    pub fn set_broadcast_state(&self, broadcasting: bool, codec_label: String, viewers: usize) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.broadcasting = broadcasting;
        inner.codec_label = codec_label;
        inner.viewers = viewers;
    }

    pub fn set_watching_state(&self, watching: bool, codec_label: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.watching_remote = watching;
        inner.codec_label = codec_label;
    }

    pub fn snapshot(&self) -> StreamSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        StreamSnapshot {
            enabled: inner.enabled,
            broadcasting: inner.broadcasting,
            watching_remote: inner.watching_remote,
            codec_label: inner.codec_label.clone(),
            bitrate_kbps: inner.quality.video_bitrate_kbps(),
            quality: inner.quality,
            viewers: inner.viewers,
        }
    }
}

pub struct P2pStreamModule {
    store: StreamStore,
    running: bool,
}

impl P2pStreamModule {
    pub fn new(store: StreamStore) -> Self {
        Self {
            store,
            running: false,
        }
    }
}

impl OpvsModule for P2pStreamModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta {
            id: "mod-p2p-stream",
            name: "P2P-Стрим (NVENC)",
            description: "Прямая раздача видео и мульти-озвучки гостям через libmpv + WebRTC",
        }
    }

    fn start(&mut self, _bus: &EventBus) -> Result<()> {
        self.store.set_active(true);
        self.running = true;
        info!("mod-p2p-stream: запущен (headless libmpv NVENC + WebRTC готов)");
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.store.set_active(false);
        self.running = false;
        info!("mod-p2p-stream: остановлен");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

#[cfg(test)]
mod quality_tests {
    use super::*;

    #[test]
    fn p2p_quality_presets_map_cleanly() {
        assert_eq!(
            P2pQualityPreset::from_id("source").video_bitrate_kbps(),
            16_000
        );
        assert_eq!(P2pQualityPreset::from_id("source").max_height(), 0);
        assert_eq!(P2pQualityPreset::from_id("1080p").max_height(), 1080);
        assert_eq!(
            P2pQualityPreset::from_id("720p").video_bitrate_kbps(),
            2_500
        );
        assert_eq!(P2pQualityPreset::from_id("480p").max_height(), 480);
        assert_eq!(
            P2pQualityPreset::from_id("unknown"),
            P2pQualityPreset::P1080
        );
    }
}
