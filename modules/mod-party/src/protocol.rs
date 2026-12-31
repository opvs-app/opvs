use anyhow::{anyhow, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use opvs_core::{IceServerConfig, RoomCipher};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartyRole {
    Host,
    Guest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub peer_id: String,
    pub nickname: String,
    pub role: PartyRole,
    pub ready: bool,
    pub audio_label: String,
    pub sub_label: String,
    pub sas_code: String,
    pub latency_ms: u32,
    #[serde(default)]
    pub watch_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: u64,
    pub sender_id: String,
    pub sender_name: String,
    pub text: String,
    pub timestamp_ms: u64,
    pub is_system: bool,
}

/// Режим совместного просмотра в умной комнате Watch-Party.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchShareKind {
    /// Синхронизация локального файла (Syncplay).
    SyncplayLocal,
    /// Синхронизация прямого URL-потока (.mp4/.m3u8/.mkv и др.).
    SyncplayStream,
    /// P2P WebRTC-раздача от хоста.
    P2pStream,
    /// Веб-кинотеатр (WebView2 + grabber.js).
    WebTheater,
}

/// Анонс/приглашение в совместную сессию просмотра внутри комнаты.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchSessionOffer {
    pub session_id: String,
    pub host_peer_id: String,
    pub host_nickname: String,
    pub kind: WatchShareKind,
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub position: f64,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub codec_label: String,
    #[serde(default)]
    pub multi_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum SyncCommand {
    Play {
        position: f64,
        seq: u64,
    },
    Pause {
        position: f64,
        seq: u64,
    },
    Seek {
        position: f64,
        seq: u64,
    },
    Rate {
        rate: f64,
        seq: u64,
    },
    StatePing {
        position: f64,
        paused: bool,
        rate: f64,
        seq: u64,
    },
    MediaChanged {
        title: String,
        duration: f64,
    },
    StreamUrl {
        url: String,
        title: String,
        quality_idx: i32,
    },
    WebUrl {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostModeration {
    Kick { peer_id: String },
    TransferHost { peer_id: String },
    LockControls { locked: bool },
}

/// Канал P2P WebRTC: отдельный контекст для комнаты, войса и видеострима.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtcChannel {
    Party,
    Voice,
    Stream,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RtcSignalPayload {
    Offer {
        channel: RtcChannel,
        sdp: String,
    },
    Answer {
        channel: RtcChannel,
        sdp: String,
    },
    IceCandidate {
        channel: RtcChannel,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    },
    Hangup {
        channel: RtcChannel,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingRtcSignal {
    pub from_peer_id: String,
    pub payload: RtcSignalPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PartyMessage {
    Hello {
        nickname: String,
        pubkey_b64: String,
        role: PartyRole,
    },
    Sync(SyncCommand),
    WatchOffer {
        offer: WatchSessionOffer,
    },
    WatchEnd {
        session_id: String,
    },
    WatchJoinState {
        session_id: Option<String>,
    },
    Chat {
        text: String,
    },
    Reaction {
        tag: String,
    },
    ReadyState {
        ready: bool,
    },
    TrackStatus {
        audio_label: String,
        sub_label: String,
    },
    HostAction {
        action: HostModeration,
    },
    RtcSignal {
        target_peer_id: String,
        payload: RtcSignalPayload,
    },
    Ping {
        target_peer_id: String,
        sent_ms: u64,
    },
    Pong {
        target_peer_id: String,
        sent_ms: u64,
    },
    TurnConfig {
        ice_servers: Vec<IceServerConfig>,
    },
}

/// Зашифрованный сетевой конверт: сервер-релей видит только room_id, sender_id и шифротекст.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedEnvelope {
    pub room_id: String,
    pub sender_id: String,
    pub epoch: u32,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

fn make_aad(room_id: &str, sender_id: &str, epoch: u32) -> String {
    format!("opvs:v1:{room_id}:{sender_id}:{epoch}")
}

impl EncryptedEnvelope {
    pub fn seal(
        cipher: &RoomCipher,
        room_id: &str,
        sender_id: &str,
        epoch: u32,
        msg: &PartyMessage,
    ) -> Result<Self> {
        let payload = serde_json::to_vec(msg)?;
        let aad = make_aad(room_id, sender_id, epoch);
        let (nonce, ciphertext) = cipher.encrypt(&payload, aad.as_bytes())?;

        Ok(Self {
            room_id: room_id.to_string(),
            sender_id: sender_id.to_string(),
            epoch,
            nonce_b64: B64.encode(nonce),
            ciphertext_b64: B64.encode(ciphertext),
        })
    }

    pub fn open(&self, cipher: &RoomCipher) -> Result<PartyMessage> {
        let nonce = B64
            .decode(self.nonce_b64.trim())
            .map_err(|e| anyhow!("Некорректный Base64 nonce: {e}"))?;
        let ciphertext = B64
            .decode(self.ciphertext_b64.trim())
            .map_err(|e| anyhow!("Некорректный Base64 ciphertext: {e}"))?;
        let aad = make_aad(&self.room_id, &self.sender_id, self.epoch);

        let plaintext = cipher.decrypt(&nonce, &ciphertext, aad.as_bytes())?;
        let msg: PartyMessage = serde_json::from_slice(&plaintext)?;
        Ok(msg)
    }
}
