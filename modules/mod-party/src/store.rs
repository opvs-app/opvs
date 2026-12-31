use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use opvs_core::{IceServerConfig, IdentityKeyPair, RoomCipher};
use rand_core::{OsRng, RngCore};
use tracing::{info, warn};

use crate::protocol::{
    ChatMessage, EncryptedEnvelope, HostModeration, IncomingRtcSignal, PartyMessage, PartyRole,
    PeerInfo, RtcSignalPayload, SyncCommand, WatchSessionOffer, WatchShareKind,
};
use crate::turn::validate_ice_servers;

const MAX_CHAT_HISTORY: usize = 200;
const MAX_SEEN_NONCES: usize = 512;
const MAX_DECLINED_SESSIONS: usize = 64;
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const MAX_VALID_RTT_MS: u64 = 60_000;
pub const DEFAULT_PEER_TIMEOUT_MS: u64 = 25_000;

/// Вычисляет одностороннюю сетевую задержку в секундах (как в WatchSync: `min(1.5, rtt_ms / 2000)`).
pub fn one_way_sec(rtt_ms: u32) -> f64 {
    ((rtt_ms as f64) / 2000.0).min(1.5)
}

#[derive(Debug, Clone)]
pub struct RoomInvite {
    pub room_id: String,
    pub room_key_b64: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct RoomSnapshot {
    pub enabled: bool,
    pub in_room: bool,
    pub room_id: String,
    pub invite_code: String,
    pub room_fingerprint: String,
    pub local_peer_id: String,
    pub local_nickname: String,
    pub is_host: bool,
    pub local_ready: bool,
    pub controls_locked: bool,
    pub worst_rtt_ms: Option<u32>,
    pub peer_rtts: HashMap<String, u32>,
    pub peers: Vec<PeerInfo>,
    pub chat: Vec<ChatMessage>,
    /// Активная общая трансляция/сессия просмотра в комнате (если кто-то поделился).
    pub active_watch_offer: Option<WatchSessionOffer>,
    /// `Some(session_id)` — участник в общем просмотре (`Shared`); `None` — в раздельном потоке (`Solo`).
    pub joined_watch_session_id: Option<String>,
    /// Входящее приглашение, ожидающее `[Принять]` / `[Отклонить]`.
    pub pending_watch_invite: Option<WatchSessionOffer>,
}

impl RoomSnapshot {
    pub fn is_in_shared_watch(&self) -> bool {
        self.in_room && self.joined_watch_session_id.is_some()
    }

    pub fn is_watch_host(&self) -> bool {
        self.in_room
            && self
                .active_watch_offer
                .as_ref()
                .is_some_and(|o| o.host_peer_id == self.local_peer_id)
    }

    pub fn can_share_watch(&self) -> bool {
        self.in_room && (!self.controls_locked || self.is_host)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct IncomingOutcome {
    pub sync_cmd: Option<SyncCommand>,
    /// Компенсация односторонней задержки до отправителя `sync_cmd` (сек).
    pub sync_sender_one_way_sec: f64,
    /// True, если вошёл новый пир и нужно отправить ему наш Hello для двустороннего SAS.
    pub reply_hello: bool,
    /// Готовый E2EE-ответ `Pong` на входящий `Ping` — нужно сразу опубликовать в WSS.
    pub reply_pong: Option<EncryptedEnvelope>,
    /// True, если обновился измеренный RTT одного из пиров.
    pub rtt_updated: bool,
    /// Адресный P2P WebRTC-сигнал (SDP Offer/Answer, ICE, Hangup), пришедший именно нам.
    pub rtc_signal: Option<IncomingRtcSignal>,
    /// Новый валидированный список ICE/TURN серверов, присланный хостом.
    pub turn_config: Option<Vec<IceServerConfig>>,
    /// Новое не-отклонённое приглашение в совместный просмотр (для уведомления в UI).
    pub watch_offer_received: Option<WatchSessionOffer>,
    /// ID сессии, в которой мы участвовали и которая завершилась (WatchEnd / кик инициатора).
    pub watch_session_ended: Option<String>,
    /// True, если изменилось состояние Watch-сессии или список её участников.
    pub watch_state_changed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    pub removed_peer_ids: Vec<String>,
    pub host_timed_out: bool,
    /// ID сессии, в которой мы участвовали, если её инициатор отвалился по таймауту.
    pub watch_session_ended: Option<String>,
}

pub fn parse_invite_code(raw: &str) -> Result<(String, String)> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '<' | '>'));
    let trimmed = trimmed.strip_prefix("opvs://join/").unwrap_or(trimmed);
    let Some((room_part, key_part)) = trimmed.split_once('#') else {
        bail!("Invalid invite format (expected ROOM_ID#KEY)");
    };
    let room_id: String = room_part
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase();
    let key: String = key_part.chars().filter(|c| !c.is_whitespace()).collect();
    if room_id.is_empty() || key.is_empty() {
        bail!("Empty room ID or key in invite");
    }
    Ok((room_id, key))
}

struct ActiveRoom {
    room_id: String,
    epoch: u32,
    cipher: RoomCipher,
    identity: IdentityKeyPair,
    local_peer_id: String,
    local_nickname: String,
    role: PartyRole,
    local_ready: bool,
    controls_locked: bool,
    sync_seq: u64,
    next_chat_id: u64,
    peers: Vec<PeerInfo>,
    peer_last_seen_ms: HashMap<String, u64>,
    peer_rtt_ms: HashMap<String, u32>,
    pending_turn_config: Option<(String, Vec<IceServerConfig>)>,
    active_watch_offer: Option<WatchSessionOffer>,
    joined_watch_session_id: Option<String>,
    pending_watch_invite: Option<WatchSessionOffer>,
    declined_watch_sessions: HashSet<String>,
    seen_order: VecDeque<String>,
    seen_set: HashSet<String>,
    chat: Vec<ChatMessage>,
}

struct PartyInner {
    enabled: bool,
    english: bool,
    room: Option<ActiveRoom>,
}

/// Потокобезопасное хранилище состояния комнаты и E2EE-сессии.
#[derive(Clone)]
pub struct PartyStore {
    inner: Arc<Mutex<PartyInner>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn random_room_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let chars: Vec<char> = bytes
        .iter()
        .map(|b| CODE_ALPHABET[(*b as usize) % CODE_ALPHABET.len()] as char)
        .collect();
    format!(
        "OPVS-{}-{}",
        chars[0..4].iter().collect::<String>(),
        chars[4..8].iter().collect::<String>()
    )
}

fn random_peer_id() -> String {
    let mut bytes = [0u8; 4];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "p-{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn random_session_id() -> String {
    let mut bytes = [0u8; 4];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "w-{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn watch_kind_label(kind: WatchShareKind, en: bool) -> &'static str {
    match (kind, en) {
        (WatchShareKind::SyncplayLocal, _) => "Syncplay",
        (WatchShareKind::SyncplayStream, true) => "Stream",
        (WatchShareKind::SyncplayStream, false) => "Поток",
        (WatchShareKind::P2pStream, true) => "P2P Stream",
        (WatchShareKind::P2pStream, false) => "P2P-стрим",
        (WatchShareKind::WebTheater, true) => "Web",
        (WatchShareKind::WebTheater, false) => "Веб",
    }
}

impl ActiveRoom {
    fn push_chat(&mut self, sender_id: &str, sender_name: &str, text: String, is_system: bool) {
        self.next_chat_id += 1;
        if self.chat.len() >= MAX_CHAT_HISTORY {
            self.chat.remove(0);
        }
        self.chat.push(ChatMessage {
            id: self.next_chat_id,
            sender_id: sender_id.to_string(),
            sender_name: sender_name.to_string(),
            text,
            timestamp_ms: now_ms(),
            is_system,
        });
    }

    fn peer_name(&self, peer_id: &str) -> String {
        if peer_id == self.local_peer_id {
            return self.local_nickname.clone();
        }
        self.peers
            .iter()
            .find(|p| p.peer_id == peer_id)
            .map(|p| p.nickname.clone())
            .unwrap_or_else(|| peer_id.to_string())
    }

    fn set_local_watch_session(&mut self, session_id: Option<String>) {
        self.joined_watch_session_id = session_id.clone();
        if let Some(me) = self
            .peers
            .iter_mut()
            .find(|p| p.peer_id == self.local_peer_id)
        {
            me.watch_session_id = session_id;
        }
    }

    /// Очищает сессию `session_id`; возвращает `Some(session_id)`, если локальный пользователь был в ней.
    fn clear_watch_session(
        &mut self,
        session_id: &str,
        announcer: Option<&str>,
        en: bool,
    ) -> Option<String> {
        let mut had_active = false;
        if self
            .active_watch_offer
            .as_ref()
            .is_some_and(|o| o.session_id == session_id)
        {
            self.active_watch_offer = None;
            had_active = true;
        }
        if self
            .pending_watch_invite
            .as_ref()
            .is_some_and(|o| o.session_id == session_id)
        {
            self.pending_watch_invite = None;
        }
        for p in &mut self.peers {
            if p.watch_session_id.as_deref() == Some(session_id) {
                p.watch_session_id = None;
            }
        }
        let local_was_joined = self.joined_watch_session_id.as_deref() == Some(session_id);
        if local_was_joined {
            self.joined_watch_session_id = None;
        }
        if had_active {
            if let Some(name) = announcer {
                let msg = if en {
                    format!("{name} ended the shared watch")
                } else {
                    format!("{name} завершил совместный просмотр")
                };
                self.push_chat("system", "OPVS", msg, true);
            }
        }
        if local_was_joined {
            Some(session_id.to_string())
        } else {
            None
        }
    }

    fn remove_peer_records(&mut self, peer_id: &str, en: bool) -> Option<String> {
        self.peers.retain(|p| p.peer_id != peer_id);
        self.peer_last_seen_ms.remove(peer_id);
        self.peer_rtt_ms.remove(peer_id);
        if self
            .pending_turn_config
            .as_ref()
            .map(|(sender, _)| sender == peer_id)
            .unwrap_or(false)
        {
            self.pending_turn_config = None;
        }
        let hosted_sid = self
            .active_watch_offer
            .as_ref()
            .filter(|o| o.host_peer_id == peer_id)
            .map(|o| o.session_id.clone());
        if let Some(sid) = hosted_sid {
            return self.clear_watch_session(&sid, None, en);
        }
        None
    }

    fn record_seen_nonce(&mut self, sender_id: &str, nonce_b64: &str) -> bool {
        let key = format!("{sender_id}:{nonce_b64}");
        if !self.seen_set.insert(key.clone()) {
            return false;
        }
        if self.seen_order.len() >= MAX_SEEN_NONCES {
            if let Some(old) = self.seen_order.pop_front() {
                self.seen_set.remove(&old);
            }
        }
        self.seen_order.push_back(key);
        true
    }

    fn seal_message(&self, msg: &PartyMessage) -> Result<EncryptedEnvelope> {
        EncryptedEnvelope::seal(
            &self.cipher,
            &self.room_id,
            &self.local_peer_id,
            self.epoch,
            msg,
        )
    }

    fn worst_rtt_ms(&self) -> Option<u32> {
        self.peer_rtt_ms.values().copied().max()
    }
}

impl Default for PartyStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PartyStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PartyInner {
                enabled: false,
                english: false,
                room: None,
            })),
        }
    }

    pub fn set_english(&self, english: bool) {
        self.inner.lock().unwrap().english = english;
    }

    pub fn set_active(&self, enabled: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.enabled = enabled;
        if !enabled {
            inner.room = None;
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap().enabled
    }

    pub fn create_room(&self, nickname: &str) -> Result<(RoomInvite, EncryptedEnvelope)> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        if !inner.enabled {
            bail!(if en {
                "mod-party module is disabled"
            } else {
                "Модуль mod-party выключен"
            });
        }

        let nick = sanitize_nick(nickname, en);
        let room_id = random_room_id();
        let peer_id = random_peer_id();
        let cipher = RoomCipher::random();
        let identity = IdentityKeyPair::generate();
        let fingerprint = cipher.fingerprint();

        let invite = RoomInvite {
            room_id: room_id.clone(),
            room_key_b64: cipher.to_b64(),
            fingerprint: fingerprint.clone(),
        };

        let self_peer = PeerInfo {
            peer_id: peer_id.clone(),
            nickname: nick.clone(),
            role: PartyRole::Host,
            ready: false,
            audio_label: String::new(),
            sub_label: String::new(),
            sas_code: fingerprint.clone(),
            latency_ms: 0,
            watch_session_id: None,
        };

        let mut room = ActiveRoom {
            room_id: room_id.clone(),
            epoch: 1,
            cipher,
            identity,
            local_peer_id: peer_id,
            local_nickname: nick.clone(),
            role: PartyRole::Host,
            local_ready: false,
            controls_locked: false,
            sync_seq: 0,
            next_chat_id: 0,
            peers: vec![self_peer],
            peer_last_seen_ms: HashMap::new(),
            peer_rtt_ms: HashMap::new(),
            pending_turn_config: None,
            active_watch_offer: None,
            joined_watch_session_id: None,
            pending_watch_invite: None,
            declined_watch_sessions: HashSet::new(),
            seen_order: VecDeque::with_capacity(MAX_SEEN_NONCES),
            seen_set: HashSet::with_capacity(MAX_SEEN_NONCES),
            chat: Vec::new(),
        };

        let created_msg = if en {
            format!("Room {room_id} created (E2EE key {fingerprint})")
        } else {
            format!("Комната {room_id} создана (E2EE ключ {fingerprint})")
        };
        room.push_chat("system", "OPVS", created_msg, true);

        let hello = room.seal_message(&PartyMessage::Hello {
            nickname: nick,
            pubkey_b64: room.identity.public_key_b64(),
            role: PartyRole::Host,
        })?;

        info!(room_id = %room.room_id, fp = %fingerprint, "mod-party: создана E2EE комната");
        inner.room = Some(room);
        Ok((invite, hello))
    }

    pub fn join_room(
        &self,
        nickname: &str,
        room_id: &str,
        room_key_b64: &str,
    ) -> Result<EncryptedEnvelope> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        if !inner.enabled {
            bail!(if en {
                "mod-party module is disabled"
            } else {
                "Модуль mod-party выключен"
            });
        }

        let clean_room = room_id.trim().to_uppercase();
        if clean_room.is_empty() {
            bail!(if en {
                "Enter a room code"
            } else {
                "Укажи код комнаты"
            });
        }

        let nick = sanitize_nick(nickname, en);
        let cipher = RoomCipher::from_b64(room_key_b64)?;
        let fingerprint = cipher.fingerprint();
        let peer_id = random_peer_id();
        let identity = IdentityKeyPair::generate();

        let self_peer = PeerInfo {
            peer_id: peer_id.clone(),
            nickname: nick.clone(),
            role: PartyRole::Guest,
            ready: false,
            audio_label: String::new(),
            sub_label: String::new(),
            sas_code: fingerprint.clone(),
            latency_ms: 0,
            watch_session_id: None,
        };

        let mut room = ActiveRoom {
            room_id: clean_room.clone(),
            epoch: 1,
            cipher,
            identity,
            local_peer_id: peer_id,
            local_nickname: nick.clone(),
            role: PartyRole::Guest,
            local_ready: false,
            controls_locked: false,
            sync_seq: 0,
            next_chat_id: 0,
            peers: vec![self_peer],
            peer_last_seen_ms: HashMap::new(),
            peer_rtt_ms: HashMap::new(),
            pending_turn_config: None,
            active_watch_offer: None,
            joined_watch_session_id: None,
            pending_watch_invite: None,
            declined_watch_sessions: HashSet::new(),
            seen_order: VecDeque::with_capacity(MAX_SEEN_NONCES),
            seen_set: HashSet::with_capacity(MAX_SEEN_NONCES),
            chat: Vec::new(),
        };

        let joined_msg = if en {
            format!("Joined room {clean_room} (E2EE key {fingerprint})")
        } else {
            format!("Вход в комнату {clean_room} (E2EE ключ {fingerprint})")
        };
        room.push_chat("system", "OPVS", joined_msg, true);

        let hello = room.seal_message(&PartyMessage::Hello {
            nickname: nick,
            pubkey_b64: room.identity.public_key_b64(),
            role: PartyRole::Guest,
        })?;

        info!(room_id = %clean_room, fp = %fingerprint, "mod-party: вход в E2EE комнату");
        inner.room = Some(room);
        Ok(hello)
    }

    pub fn leave_room(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(room) = inner.room.take() {
            info!(room_id = %room.room_id, "mod-party: выход из комнаты");
        }
    }

    pub fn send_chat(&self, text: &str) -> Result<EncryptedEnvelope> {
        let trimmed = text.trim();
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        if trimmed.is_empty() {
            bail!(if en {
                "Empty message"
            } else {
                "Пустое сообщение"
            });
        }
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        let env = room.seal_message(&PartyMessage::Chat {
            text: trimmed.to_string(),
        })?;
        let pid = room.local_peer_id.clone();
        let nick = room.local_nickname.clone();
        room.push_chat(&pid, &nick, trimmed.to_string(), false);
        Ok(env)
    }

    pub fn hello_envelope(&self) -> Result<EncryptedEnvelope> {
        let inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_ref() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        room.seal_message(&PartyMessage::Hello {
            nickname: room.local_nickname.clone(),
            pubkey_b64: room.identity.public_key_b64(),
            role: room.role,
        })
    }

    pub fn send_ping(&self) -> Result<EncryptedEnvelope> {
        let inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_ref() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        room.seal_message(&PartyMessage::Ping {
            target_peer_id: "*".to_string(),
            sent_ms: now_ms(),
        })
    }

    pub fn send_turn_config(&self, ice_servers: &[IceServerConfig]) -> Result<EncryptedEnvelope> {
        let valid = validate_ice_servers(ice_servers)?;
        let inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_ref() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if room.role != PartyRole::Host {
            bail!(if en {
                "Only host can broadcast TURN settings"
            } else {
                "Только хост может рассылать настройки TURN"
            });
        }
        room.seal_message(&PartyMessage::TurnConfig { ice_servers: valid })
    }

    pub fn send_reaction(&self, tag: &str) -> Result<EncryptedEnvelope> {
        let clean = tag.trim();
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        if clean.is_empty() {
            bail!(if en {
                "Empty reaction"
            } else {
                "Пустая реакция"
            });
        }
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        let env = room.seal_message(&PartyMessage::Reaction {
            tag: clean.to_string(),
        })?;
        let nick = room.local_nickname.clone();
        let label = if en { "Reaction" } else { "Реакция" };
        room.push_chat("system", label, format!("{nick}: [{clean}]"), true);
        Ok(env)
    }

    pub fn toggle_ready(&self) -> Result<(bool, EncryptedEnvelope)> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        room.local_ready = !room.local_ready;
        let ready = room.local_ready;
        if let Some(me) = room
            .peers
            .iter_mut()
            .find(|p| p.peer_id == room.local_peer_id)
        {
            me.ready = ready;
        }
        let env = room.seal_message(&PartyMessage::ReadyState { ready })?;
        Ok((ready, env))
    }

    /// Анонсирует совместный просмотр в комнате и переводит инициатора в режим `Shared`.
    #[allow(clippy::too_many_arguments)]
    pub fn share_watch_session(
        &self,
        kind: WatchShareKind,
        title: String,
        url: String,
        duration: f64,
        position: f64,
        paused: bool,
        codec_label: String,
        multi_audio: bool,
    ) -> Result<(WatchSessionOffer, EncryptedEnvelope)> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if room.role != PartyRole::Host && room.controls_locked {
            bail!(if en {
                "Sharing is locked by host"
            } else {
                "Запуск общего просмотра заблокирован хостом"
            });
        }
        if kind == WatchShareKind::P2pStream && room.role != PartyRole::Host {
            bail!(if en {
                "Only room host can broadcast a P2P stream"
            } else {
                "Раздавать P2P-стрим может только хост комнаты"
            });
        }

        let clean_title = title.trim();
        let final_title = if clean_title.is_empty() {
            watch_kind_label(kind, en).to_string()
        } else {
            clean_title.chars().take(120).collect()
        };

        let offer = WatchSessionOffer {
            session_id: random_session_id(),
            host_peer_id: room.local_peer_id.clone(),
            host_nickname: room.local_nickname.clone(),
            kind,
            title: final_title.clone(),
            url,
            duration: duration.max(0.0),
            position: position.max(0.0),
            paused,
            codec_label,
            multi_audio,
        };

        let env = room.seal_message(&PartyMessage::WatchOffer {
            offer: offer.clone(),
        })?;
        room.active_watch_offer = Some(offer.clone());
        room.pending_watch_invite = None;
        room.set_local_watch_session(Some(offer.session_id.clone()));

        let kind_lbl = watch_kind_label(kind, en);
        let nick = room.local_nickname.clone();
        let msg = if en {
            format!("{nick} shared {kind_lbl}: {final_title}")
        } else {
            format!("{nick} поделился ({kind_lbl}): {final_title}")
        };
        room.push_chat("system", "OPVS", msg, true);
        Ok((offer, env))
    }

    /// Обновляет метаданные (URL/название/позицию) нашей активной трансляции для поздних гостей.
    pub fn update_hosted_offer(
        &self,
        title: Option<String>,
        url: Option<String>,
        duration: Option<f64>,
        position: Option<f64>,
        paused: Option<bool>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let Some(room) = inner.room.as_mut() else {
            return;
        };
        let local_id = room.local_peer_id.clone();
        let Some(offer) = room.active_watch_offer.as_mut() else {
            return;
        };
        if offer.host_peer_id != local_id {
            return;
        }
        if let Some(t) = title {
            let clean = t.trim();
            if !clean.is_empty() {
                offer.title = clean.chars().take(120).collect();
            }
        }
        if let Some(u) = url {
            offer.url = u;
        }
        if let Some(d) = duration {
            offer.duration = d.max(0.0);
        }
        if let Some(p) = position {
            offer.position = p.max(0.0);
        }
        if let Some(ps) = paused {
            offer.paused = ps;
        }
    }

    /// Формирует повторный конверт `WatchOffer` для вошедшего позднее участника (если мы инициатор).
    pub fn hosted_watch_offer_envelope(
        &self,
        position: Option<f64>,
        paused: Option<bool>,
    ) -> Option<EncryptedEnvelope> {
        let mut inner = self.inner.lock().unwrap();
        let room = inner.room.as_mut()?;
        let local_id = room.local_peer_id.clone();
        let offer = room.active_watch_offer.as_mut()?;
        if offer.host_peer_id != local_id {
            return None;
        }
        if let Some(p) = position {
            offer.position = p.max(0.0);
        }
        if let Some(ps) = paused {
            offer.paused = ps;
        }
        let cloned = offer.clone();
        room.seal_message(&PartyMessage::WatchOffer { offer: cloned })
            .ok()
    }

    /// Формирует конверт `WatchJoinState` для синхронизации статуса участия с новым пиром.
    pub fn watch_join_state_envelope(&self) -> Option<EncryptedEnvelope> {
        let inner = self.inner.lock().unwrap();
        let room = inner.room.as_ref()?;
        let sid = room.joined_watch_session_id.clone()?;
        room.seal_message(&PartyMessage::WatchJoinState {
            session_id: Some(sid),
        })
        .ok()
    }

    /// Принимает приглашение (из баннера или из карточки комнаты) и переходит в режим `Shared`.
    pub fn accept_watch_session(
        &self,
        session_id: Option<&str>,
    ) -> Result<(WatchSessionOffer, EncryptedEnvelope)> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };

        let offer = if let Some(target_sid) = session_id {
            room.pending_watch_invite
                .as_ref()
                .filter(|o| o.session_id == target_sid)
                .or_else(|| {
                    room.active_watch_offer
                        .as_ref()
                        .filter(|o| o.session_id == target_sid)
                })
                .cloned()
        } else {
            room.pending_watch_invite
                .clone()
                .or_else(|| room.active_watch_offer.clone())
        };

        let Some(offer) = offer else {
            bail!(if en {
                "No active watch invitation"
            } else {
                "Нет активного приглашения на просмотр"
            });
        };

        room.pending_watch_invite = None;
        room.declined_watch_sessions.remove(&offer.session_id);
        room.set_local_watch_session(Some(offer.session_id.clone()));

        let env = room.seal_message(&PartyMessage::WatchJoinState {
            session_id: Some(offer.session_id.clone()),
        })?;
        Ok((offer, env))
    }

    /// Отклоняет текущее всплывающее приглашение (в карточке комнаты сессия остаётся доступной).
    pub fn decline_watch_invite(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(room) = inner.room.as_mut() else {
            return false;
        };
        if let Some(offer) = room.pending_watch_invite.take() {
            if room.declined_watch_sessions.len() >= MAX_DECLINED_SESSIONS {
                room.declined_watch_sessions.clear();
            }
            room.declined_watch_sessions.insert(offer.session_id);
            true
        } else {
            false
        }
    }

    /// Выход из совместного просмотра обратно в `Solo` (или завершение сессии, если мы её инициатор).
    pub fn leave_watch_session(&self) -> Result<Option<EncryptedEnvelope>> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            return Ok(None);
        };

        let is_initiator = room
            .active_watch_offer
            .as_ref()
            .is_some_and(|o| o.host_peer_id == room.local_peer_id);

        if is_initiator {
            let sid = room
                .active_watch_offer
                .as_ref()
                .map(|o| o.session_id.clone())
                .unwrap_or_default();
            let env = room.seal_message(&PartyMessage::WatchEnd {
                session_id: sid.clone(),
            })?;
            let nick = room.local_nickname.clone();
            let _ = room.clear_watch_session(&sid, Some(&nick), en);
            return Ok(Some(env));
        }

        if let Some(sid) = room.joined_watch_session_id.clone() {
            if room.declined_watch_sessions.len() >= MAX_DECLINED_SESSIONS {
                room.declined_watch_sessions.clear();
            }
            room.declined_watch_sessions.insert(sid);
            room.set_local_watch_session(None);
            let env = room.seal_message(&PartyMessage::WatchJoinState { session_id: None })?;
            return Ok(Some(env));
        }

        Ok(None)
    }

    /// Завершает нашу активную трансляцию, только если она указанного типа (например при стопе P2P).
    pub fn stop_hosted_watch_session_if_kind(
        &self,
        kind: WatchShareKind,
    ) -> Result<Option<EncryptedEnvelope>> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            return Ok(None);
        };
        let matches = room
            .active_watch_offer
            .as_ref()
            .is_some_and(|o| o.host_peer_id == room.local_peer_id && o.kind == kind);
        if !matches {
            return Ok(None);
        }
        let sid = room
            .active_watch_offer
            .as_ref()
            .map(|o| o.session_id.clone())
            .unwrap_or_default();
        let env = room.seal_message(&PartyMessage::WatchEnd {
            session_id: sid.clone(),
        })?;
        let nick = room.local_nickname.clone();
        let _ = room.clear_watch_session(&sid, Some(&nick), en);
        Ok(Some(env))
    }

    pub fn send_sync(&self, mut cmd: SyncCommand) -> Result<EncryptedEnvelope> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if room.joined_watch_session_id.is_none() {
            bail!(if en {
                "Not in a shared watch session"
            } else {
                "Синхронизация не активна (раздельный режим)"
            });
        }
        if room.role != PartyRole::Host && room.controls_locked {
            bail!(if en {
                "Player controls are locked by host"
            } else {
                "Управление плеером заблокировано хостом"
            });
        }
        room.sync_seq += 1;
        let seq = room.sync_seq;
        match &mut cmd {
            SyncCommand::Play { seq: s, .. }
            | SyncCommand::Pause { seq: s, .. }
            | SyncCommand::Seek { seq: s, .. }
            | SyncCommand::Rate { seq: s, .. }
            | SyncCommand::StatePing { seq: s, .. } => *s = seq,
            SyncCommand::MediaChanged { title, duration } => {
                if let Some(offer) = room.active_watch_offer.as_mut() {
                    if room.joined_watch_session_id.as_deref() == Some(offer.session_id.as_str()) {
                        offer.title = title.clone();
                        offer.duration = (*duration).max(0.0);
                    }
                }
            }
            SyncCommand::StreamUrl { url, title, .. } => {
                if let Some(offer) = room.active_watch_offer.as_mut() {
                    if room.joined_watch_session_id.as_deref() == Some(offer.session_id.as_str()) {
                        offer.url = url.clone();
                        offer.title = title.clone();
                    }
                }
            }
            SyncCommand::WebUrl { url } => {
                if let Some(offer) = room.active_watch_offer.as_mut() {
                    if room.joined_watch_session_id.as_deref() == Some(offer.session_id.as_str()) {
                        offer.url = url.clone();
                    }
                }
            }
        }
        room.seal_message(&PartyMessage::Sync(cmd))
    }

    pub fn set_controls_locked(&self, locked: bool) -> Result<EncryptedEnvelope> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if room.role != PartyRole::Host {
            bail!(if en {
                "Only host can lock controls"
            } else {
                "Только хост может менять блокировку управления"
            });
        }
        room.controls_locked = locked;
        room.seal_message(&PartyMessage::HostAction {
            action: HostModeration::LockControls { locked },
        })
    }

    pub fn kick_peer(&self, peer_id: &str) -> Result<EncryptedEnvelope> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if room.role != PartyRole::Host {
            bail!(if en {
                "Only host can kick participants"
            } else {
                "Только хост может исключать участников"
            });
        }
        if peer_id == room.local_peer_id {
            bail!(if en {
                "Cannot kick yourself"
            } else {
                "Нельзя исключить самого себя"
            });
        }
        if !room.peers.iter().any(|p| p.peer_id == peer_id) {
            bail!(if en {
                "Participant not found"
            } else {
                "Участник не найден"
            });
        }
        let target_name = room.peer_name(peer_id);
        let env = room.seal_message(&PartyMessage::HostAction {
            action: HostModeration::Kick {
                peer_id: peer_id.to_string(),
            },
        })?;
        let _ = room.remove_peer_records(peer_id, en);
        let msg = if en {
            format!("{target_name} was kicked from the room")
        } else {
            format!("{target_name} исключён из комнаты")
        };
        room.push_chat("system", "OPVS", msg, true);
        info!(peer_id = %peer_id, "mod-party: хост исключил участника");
        Ok(env)
    }

    pub fn transfer_host(&self, peer_id: &str) -> Result<EncryptedEnvelope> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if room.role != PartyRole::Host {
            bail!(if en {
                "Only host can transfer host role"
            } else {
                "Только хост может передать права"
            });
        }
        if peer_id == room.local_peer_id {
            bail!(if en {
                "You are already the host"
            } else {
                "Ты уже хост этой комнаты"
            });
        }
        if !room.peers.iter().any(|p| p.peer_id == peer_id) {
            bail!(if en {
                "Participant not found"
            } else {
                "Участник не найден"
            });
        }
        let target_name = room.peer_name(peer_id);
        let env = room.seal_message(&PartyMessage::HostAction {
            action: HostModeration::TransferHost {
                peer_id: peer_id.to_string(),
            },
        })?;
        for p in &mut room.peers {
            p.role = if p.peer_id == peer_id {
                PartyRole::Host
            } else {
                PartyRole::Guest
            };
        }
        room.role = PartyRole::Guest;
        let msg = if en {
            format!("Host transferred to: {target_name}")
        } else {
            format!("Права хоста переданы: {target_name}")
        };
        room.push_chat("system", "OPVS", msg, true);
        info!(peer_id = %peer_id, "mod-party: права хоста переданы");
        Ok(env)
    }

    /// Упаковывает адресный P2P WebRTC-сигнал (SDP/ICE/Hangup) в E2EE-конверт.
    pub fn send_rtc_signal(
        &self,
        target_peer_id: &str,
        payload: RtcSignalPayload,
    ) -> Result<EncryptedEnvelope> {
        let target = target_peer_id.trim();
        let inner = self.inner.lock().unwrap();
        let en = inner.english;
        if target.is_empty() {
            bail!(if en {
                "Missing WebRTC signal target"
            } else {
                "Не указан получатель WebRTC-сигнала"
            });
        }
        let Some(room) = inner.room.as_ref() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        room.seal_message(&PartyMessage::RtcSignal {
            target_peer_id: target.to_string(),
            payload,
        })
    }

    /// Применяет прямые замеры RTT из `PartyMesh` (и продлевает `last_seen` для живых P2P-пиров).
    pub fn apply_p2p_rtts(&self, rtts: &HashMap<String, u32>) -> bool {
        if rtts.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        let Some(room) = inner.room.as_mut() else {
            return false;
        };
        let seen_now = now_ms();
        let mut changed = false;
        for (pid, &rtt_ms) in rtts {
            if pid == &room.local_peer_id {
                continue;
            }
            if !room.peers.iter().any(|p| p.peer_id == *pid) {
                continue;
            }
            room.peer_last_seen_ms.insert(pid.clone(), seen_now);
            if room.peer_rtt_ms.get(pid).copied() != Some(rtt_ms) {
                room.peer_rtt_ms.insert(pid.clone(), rtt_ms);
                changed = true;
            }
            if let Some(p) = room.peers.iter_mut().find(|p| p.peer_id == *pid) {
                if p.latency_ms != rtt_ms {
                    p.latency_ms = rtt_ms;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Удаляет удалённых участников, от которых не было пакетов дольше `timeout_ms`.
    pub fn prune_stale_peers(&self, timeout_ms: u64) -> PruneOutcome {
        self.prune_stale_peers_at(now_ms(), timeout_ms)
    }

    pub(crate) fn prune_stale_peers_at(&self, now: u64, timeout_ms: u64) -> PruneOutcome {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            return PruneOutcome::default();
        };

        let stale: Vec<(String, String, bool)> = room
            .peers
            .iter()
            .filter(|p| p.peer_id != room.local_peer_id)
            .filter(|p| {
                room.peer_last_seen_ms
                    .get(&p.peer_id)
                    .map(|&ts| now.saturating_sub(ts) > timeout_ms)
                    .unwrap_or(false)
            })
            .map(|p| {
                (
                    p.peer_id.clone(),
                    p.nickname.clone(),
                    p.role == PartyRole::Host,
                )
            })
            .collect();

        if stale.is_empty() {
            return PruneOutcome::default();
        }

        let mut outcome = PruneOutcome::default();
        for (pid, name, was_host) in stale {
            if let Some(ended_sid) = room.remove_peer_records(&pid, en) {
                outcome.watch_session_ended = Some(ended_sid);
            }
            let msg = if en {
                format!("{name} lost connection (timeout)")
            } else {
                format!("{name} потерял связь (таймаут)")
            };
            room.push_chat("system", "OPVS", msg, true);
            warn!(peer_id = %pid, was_host, "mod-party: участник удалён по таймауту");
            outcome.removed_peer_ids.push(pid);
            if was_host {
                outcome.host_timed_out = true;
            }
        }
        outcome
    }

    /// Расшифровывает входящий конверт, обновляет состояние комнаты и возвращает исход обработки.
    pub fn handle_incoming(&self, env: &EncryptedEnvelope) -> Result<IncomingOutcome> {
        let mut inner = self.inner.lock().unwrap();
        let en = inner.english;
        let Some(room) = inner.room.as_mut() else {
            bail!(if en {
                "No active room"
            } else {
                "Нет активной комнаты"
            });
        };
        if env.room_id != room.room_id {
            bail!("Envelope from another room: {}", env.room_id);
        }
        if env.sender_id == room.local_peer_id {
            return Ok(IncomingOutcome::default());
        }

        let msg = env.open(&room.cipher)?;
        // Дедупликация между P2P DataChannel и Dual-Active WSS + защита от replay
        if !room.record_seen_nonce(&env.sender_id, &env.nonce_b64) {
            return Ok(IncomingOutcome::default());
        }

        let sender = env.sender_id.clone();
        let seen_now = now_ms();
        room.peer_last_seen_ms.insert(sender.clone(), seen_now);

        match msg {
            PartyMessage::Hello {
                nickname,
                pubkey_b64,
                role,
            } => {
                let sas = room
                    .identity
                    .derive_pairwise_b64(&pubkey_b64, &room.room_id)
                    .map(|s| s.sas_code)
                    .unwrap_or_else(|_| "ERR-SAS".into());

                let has_other_host = room.role == PartyRole::Host
                    || room
                        .peers
                        .iter()
                        .any(|p| p.peer_id != sender && p.role == PartyRole::Host);
                let effective_role =
                    if let Some(existing) = room.peers.iter().find(|p| p.peer_id == sender) {
                        if existing.role == PartyRole::Guest || has_other_host {
                            PartyRole::Guest
                        } else {
                            role
                        }
                    } else if has_other_host {
                        PartyRole::Guest
                    } else {
                        role
                    };

                let mut is_new_peer = false;
                if let Some(existing) = room.peers.iter_mut().find(|p| p.peer_id == sender) {
                    existing.nickname = nickname.clone();
                    existing.role = effective_role;
                    existing.sas_code = sas.clone();
                } else {
                    is_new_peer = true;
                    room.peers.push(PeerInfo {
                        peer_id: sender.clone(),
                        nickname: nickname.clone(),
                        role: effective_role,
                        ready: false,
                        audio_label: String::new(),
                        sub_label: String::new(),
                        sas_code: sas.clone(),
                        latency_ms: 0,
                        watch_session_id: None,
                    });
                    let join_msg = if en {
                        format!("{nickname} joined the room (SAS: {sas})")
                    } else {
                        format!("{nickname} вошёл в комнату (SAS: {sas})")
                    };
                    room.push_chat("system", "OPVS", join_msg, true);
                }

                let mut turn_config = None;
                if let Some((pending_sender, pending_ice)) = room.pending_turn_config.take() {
                    if pending_sender == sender {
                        if effective_role == PartyRole::Host && room.role != PartyRole::Host {
                            info!(
                                count = pending_ice.len(),
                                "mod-party: применён отложенный TURN_CONFIG от хоста"
                            );
                            turn_config = Some(pending_ice);
                        }
                    } else {
                        room.pending_turn_config = Some((pending_sender, pending_ice));
                    }
                }

                Ok(IncomingOutcome {
                    reply_hello: is_new_peer,
                    turn_config,
                    ..Default::default()
                })
            }
            PartyMessage::WatchOffer { mut offer } => {
                let sender_is_host = room
                    .peers
                    .iter()
                    .any(|p| p.peer_id == sender && p.role == PartyRole::Host);
                if room.controls_locked && !sender_is_host {
                    warn!(sender = %sender, "Игнор WatchOffer от гостя при блокировке управления");
                    return Ok(IncomingOutcome::default());
                }
                if offer.kind == WatchShareKind::P2pStream && !sender_is_host {
                    warn!(sender = %sender, "Игнор P2pStream WatchOffer от не-хоста");
                    return Ok(IncomingOutcome::default());
                }

                offer.host_peer_id = sender.clone();
                if offer.host_nickname.trim().is_empty() {
                    offer.host_nickname = room.peer_name(&sender);
                }
                let sid = offer.session_id.clone();

                let is_brand_new = room
                    .active_watch_offer
                    .as_ref()
                    .map(|cur| cur.session_id != sid)
                    .unwrap_or(true);

                // Если прежняя сессия была от другого или того же хоста и заменена новой — очищаем старые ссылки
                let mut ended_old_local = None;
                if is_brand_new {
                    if let Some(prev_sid) = room
                        .active_watch_offer
                        .as_ref()
                        .map(|o| o.session_id.clone())
                    {
                        ended_old_local = room.clear_watch_session(&prev_sid, None, en);
                    }
                    let kind_lbl = watch_kind_label(offer.kind, en);
                    let host_name = offer.host_nickname.clone();
                    let title = offer.title.clone();
                    let msg = if en {
                        format!("{host_name} shared {kind_lbl}: {title}")
                    } else {
                        format!("{host_name} поделился ({kind_lbl}): {title}")
                    };
                    room.push_chat("system", "OPVS", msg, true);
                }

                if let Some(p) = room.peers.iter_mut().find(|p| p.peer_id == sender) {
                    p.watch_session_id = Some(sid.clone());
                }
                room.active_watch_offer = Some(offer.clone());

                let already_joined = room.joined_watch_session_id.as_deref() == Some(sid.as_str());
                let declined = room.declined_watch_sessions.contains(&sid);
                let mut watch_offer_received = None;
                if !already_joined && !declined {
                    room.pending_watch_invite = Some(offer.clone());
                    watch_offer_received = Some(offer);
                }

                Ok(IncomingOutcome {
                    watch_offer_received,
                    watch_session_ended: ended_old_local,
                    watch_state_changed: true,
                    ..Default::default()
                })
            }
            PartyMessage::WatchEnd { session_id } => {
                let sender_is_room_host = room
                    .peers
                    .iter()
                    .any(|p| p.peer_id == sender && p.role == PartyRole::Host);
                let sender_is_offer_host = room
                    .active_watch_offer
                    .as_ref()
                    .is_some_and(|o| o.session_id == session_id && o.host_peer_id == sender);
                if !sender_is_offer_host && !sender_is_room_host {
                    return Ok(IncomingOutcome::default());
                }
                let name = room.peer_name(&sender);
                let ended = room.clear_watch_session(&session_id, Some(&name), en);
                Ok(IncomingOutcome {
                    watch_session_ended: ended,
                    watch_state_changed: true,
                    ..Default::default()
                })
            }
            PartyMessage::WatchJoinState { session_id } => {
                if let Some(p) = room.peers.iter_mut().find(|p| p.peer_id == sender) {
                    p.watch_session_id = session_id;
                }
                Ok(IncomingOutcome {
                    watch_state_changed: true,
                    ..Default::default()
                })
            }
            PartyMessage::Chat { text } => {
                let name = room.peer_name(&sender);
                room.push_chat(&sender, &name, text, false);
                Ok(IncomingOutcome::default())
            }
            PartyMessage::Reaction { tag } => {
                let name = room.peer_name(&sender);
                let label = if en { "Reaction" } else { "Реакция" };
                room.push_chat("system", label, format!("{name}: [{tag}]"), true);
                Ok(IncomingOutcome::default())
            }
            PartyMessage::ReadyState { ready } => {
                let name = room.peer_name(&sender);
                if let Some(p) = room.peers.iter_mut().find(|p| p.peer_id == sender) {
                    p.ready = ready;
                }
                let text = if en {
                    format!("{name} {}", if ready { "is ready" } else { "is not ready" })
                } else {
                    format!(
                        "{name} {}",
                        if ready {
                            "готов к просмотру"
                        } else {
                            "снял готовность"
                        }
                    )
                };
                room.push_chat("system", "OPVS", text, true);
                Ok(IncomingOutcome::default())
            }
            PartyMessage::TrackStatus {
                audio_label,
                sub_label,
            } => {
                if let Some(p) = room.peers.iter_mut().find(|p| p.peer_id == sender) {
                    p.audio_label = audio_label;
                    p.sub_label = sub_label;
                }
                Ok(IncomingOutcome::default())
            }
            PartyMessage::HostAction { action } => {
                let sender_is_host = room
                    .peers
                    .iter()
                    .any(|p| p.peer_id == sender && p.role == PartyRole::Host);
                if !sender_is_host {
                    warn!(sender = %sender, "Отклонена HostAction от не-хоста");
                    return Ok(IncomingOutcome::default());
                }
                let mut watch_session_ended = None;
                match action {
                    HostModeration::LockControls { locked } => {
                        room.controls_locked = locked;
                        let text = match (en, locked) {
                            (true, true) => "Host locked controls for guests",
                            (true, false) => "Host unlocked controls for everyone",
                            (false, true) => "Хост заблокировал перемотку для гостей",
                            (false, false) => "Хост открыл управление для всех",
                        };
                        room.push_chat("system", "OPVS", text.into(), true);
                    }
                    HostModeration::Kick { peer_id } => {
                        if peer_id == room.local_peer_id {
                            warn!("mod-party: хост исключил нас из комнаты");
                            watch_session_ended = room.joined_watch_session_id.clone();
                            inner.room = None;
                        } else {
                            let target_name = room.peer_name(&peer_id);
                            watch_session_ended = room.remove_peer_records(&peer_id, en);
                            let msg = if en {
                                format!("{target_name} was kicked from the room")
                            } else {
                                format!("{target_name} исключён из комнаты")
                            };
                            room.push_chat("system", "OPVS", msg, true);
                        }
                    }
                    HostModeration::TransferHost { peer_id } => {
                        if !room.peers.iter().any(|p| p.peer_id == peer_id) {
                            warn!(peer_id = %peer_id, "Отклонён TransferHost для неизвестного участника");
                            return Ok(IncomingOutcome::default());
                        }
                        let target_name = room.peer_name(&peer_id);
                        for p in &mut room.peers {
                            p.role = if p.peer_id == peer_id {
                                PartyRole::Host
                            } else {
                                PartyRole::Guest
                            };
                        }
                        room.role = if peer_id == room.local_peer_id {
                            PartyRole::Host
                        } else {
                            PartyRole::Guest
                        };
                        let msg = if en {
                            format!("New room host: {target_name}")
                        } else {
                            format!("Новый хост комнаты: {target_name}")
                        };
                        room.push_chat("system", "OPVS", msg, true);
                    }
                }
                Ok(IncomingOutcome {
                    watch_state_changed: watch_session_ended.is_some(),
                    watch_session_ended,
                    ..Default::default()
                })
            }
            PartyMessage::Sync(cmd) => {
                // В раздельном режиме (Solo) входящая синхра полностью игнорируется
                let Some(my_sid) = room.joined_watch_session_id.clone() else {
                    return Ok(IncomingOutcome::default());
                };
                if let Some(peer) = room.peers.iter().find(|p| p.peer_id == sender) {
                    if let Some(peer_sid) = peer.watch_session_id.as_deref() {
                        if peer_sid != my_sid {
                            return Ok(IncomingOutcome::default());
                        }
                    }
                }
                let sender_is_host = room
                    .peers
                    .iter()
                    .any(|p| p.peer_id == sender && p.role == PartyRole::Host);
                if room.controls_locked && !sender_is_host {
                    warn!(sender = %sender, "Игнор Sync от гостя при блокировке управления");
                    return Ok(IncomingOutcome::default());
                }
                let sender_name = room.peer_name(&sender);
                let mut watch_state_changed = false;
                match &cmd {
                    SyncCommand::MediaChanged { title, duration } => {
                        if let Some(offer) = room.active_watch_offer.as_mut() {
                            if offer.session_id == my_sid {
                                offer.title = title.clone();
                                offer.duration = (*duration).max(0.0);
                                watch_state_changed = true;
                            }
                        }
                        let msg = if en {
                            format!("{sender_name} opened local file: {title}")
                        } else {
                            format!("{sender_name} открыл локальный файл: {title}")
                        };
                        room.push_chat("system", "OPVS", msg, true);
                    }
                    SyncCommand::StreamUrl { url, title, .. } => {
                        if let Some(offer) = room.active_watch_offer.as_mut() {
                            if offer.session_id == my_sid {
                                offer.url = url.clone();
                                offer.title = title.clone();
                                watch_state_changed = true;
                            }
                        }
                        let msg = if en {
                            format!("{sender_name} started stream: {title}")
                        } else {
                            format!("{sender_name} запустил стрим: {title}")
                        };
                        room.push_chat("system", "OPVS", msg, true);
                    }
                    SyncCommand::WebUrl { url } => {
                        if let Some(offer) = room.active_watch_offer.as_mut() {
                            if offer.session_id == my_sid {
                                offer.url = url.clone();
                                watch_state_changed = true;
                            }
                        }
                        let msg = if en {
                            format!("{sender_name} opened site: {url}")
                        } else {
                            format!("{sender_name} открыл сайт: {url}")
                        };
                        room.push_chat("system", "OPVS", msg, true);
                    }
                    _ => {}
                }
                let sender_rtt = room.peer_rtt_ms.get(&sender).copied().unwrap_or(0);
                Ok(IncomingOutcome {
                    sync_cmd: Some(cmd),
                    sync_sender_one_way_sec: one_way_sec(sender_rtt),
                    watch_state_changed,
                    ..Default::default()
                })
            }
            PartyMessage::RtcSignal {
                target_peer_id,
                payload,
            } => {
                if target_peer_id == room.local_peer_id || target_peer_id == "*" {
                    Ok(IncomingOutcome {
                        rtc_signal: Some(IncomingRtcSignal {
                            from_peer_id: sender,
                            payload,
                        }),
                        ..Default::default()
                    })
                } else {
                    Ok(IncomingOutcome::default())
                }
            }
            PartyMessage::Ping {
                target_peer_id,
                sent_ms,
            } => {
                if target_peer_id == room.local_peer_id || target_peer_id == "*" {
                    let reply_pong = room
                        .seal_message(&PartyMessage::Pong {
                            target_peer_id: sender,
                            sent_ms,
                        })
                        .ok();
                    Ok(IncomingOutcome {
                        reply_pong,
                        ..Default::default()
                    })
                } else {
                    Ok(IncomingOutcome::default())
                }
            }
            PartyMessage::Pong {
                target_peer_id,
                sent_ms,
            } => {
                if target_peer_id != room.local_peer_id {
                    return Ok(IncomingOutcome::default());
                }
                let mut updated = false;
                if let Some(rtt) = seen_now.checked_sub(sent_ms) {
                    if rtt < MAX_VALID_RTT_MS {
                        let rtt_u32 = rtt as u32;
                        room.peer_rtt_ms.insert(sender.clone(), rtt_u32);
                        if let Some(p) = room.peers.iter_mut().find(|p| p.peer_id == sender) {
                            p.latency_ms = rtt_u32;
                        }
                        updated = true;
                    }
                }
                Ok(IncomingOutcome {
                    rtt_updated: updated,
                    ..Default::default()
                })
            }
            PartyMessage::TurnConfig { ice_servers } => {
                if room.role == PartyRole::Host {
                    warn!(sender = %sender, "Отклонён TurnConfig: мы сами хост");
                    return Ok(IncomingOutcome::default());
                }
                match room.peers.iter().find(|p| p.peer_id == sender) {
                    Some(p) if p.role != PartyRole::Host => {
                        warn!(sender = %sender, "Отклонён TurnConfig от не-хоста");
                        return Ok(IncomingOutcome::default());
                    }
                    None => {
                        if let Ok(valid) = validate_ice_servers(&ice_servers) {
                            room.pending_turn_config = Some((sender, valid));
                        }
                        return Ok(IncomingOutcome::default());
                    }
                    Some(_) => {}
                }
                match validate_ice_servers(&ice_servers) {
                    Ok(valid) => {
                        info!(
                            count = valid.len(),
                            "mod-party: получены настройки TURN от хоста"
                        );
                        Ok(IncomingOutcome {
                            turn_config: Some(valid),
                            ..Default::default()
                        })
                    }
                    Err(err) => {
                        warn!("mod-party: отклонён некорректный TurnConfig от хоста: {err}");
                        Ok(IncomingOutcome::default())
                    }
                }
            }
        }
    }

    pub fn snapshot(&self) -> RoomSnapshot {
        let inner = self.inner.lock().unwrap();
        match inner.room.as_ref() {
            Some(r) => RoomSnapshot {
                enabled: inner.enabled,
                in_room: true,
                room_id: r.room_id.clone(),
                invite_code: format!("{}#{}", r.room_id, r.cipher.to_b64()),
                room_fingerprint: r.cipher.fingerprint(),
                local_peer_id: r.local_peer_id.clone(),
                local_nickname: r.local_nickname.clone(),
                is_host: r.role == PartyRole::Host,
                local_ready: r.local_ready,
                controls_locked: r.controls_locked,
                worst_rtt_ms: r.worst_rtt_ms(),
                peer_rtts: r.peer_rtt_ms.clone(),
                peers: r.peers.clone(),
                chat: r.chat.clone(),
                active_watch_offer: r.active_watch_offer.clone(),
                joined_watch_session_id: r.joined_watch_session_id.clone(),
                pending_watch_invite: r.pending_watch_invite.clone(),
            },
            None => RoomSnapshot {
                enabled: inner.enabled,
                in_room: false,
                room_id: String::new(),
                invite_code: String::new(),
                room_fingerprint: String::new(),
                local_peer_id: String::new(),
                local_nickname: String::new(),
                is_host: false,
                local_ready: false,
                controls_locked: false,
                worst_rtt_ms: None,
                peer_rtts: HashMap::new(),
                peers: Vec::new(),
                chat: Vec::new(),
                active_watch_offer: None,
                joined_watch_session_id: None,
                pending_watch_invite: None,
            },
        }
    }
}

fn sanitize_nick(raw: &str, en: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        if en { "Viewer" } else { "Участник" }.into()
    } else {
        trimmed.chars().take(24).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_mode_localizes_system_chat_and_default_nick() {
        let store = PartyStore::new();
        store.set_active(true);
        store.set_english(true);

        let (_invite, _hello) = store.create_room("   ").unwrap();
        let snap = store.snapshot();
        assert_eq!(snap.local_nickname, "Viewer");
        assert!(snap.chat[0].text.starts_with("Room "));
        assert!(snap.chat[0].text.contains("created (E2EE key"));
    }

    #[test]
    fn parse_invite_code_handles_url_safe_quotes_and_spaces() {
        let (room, key) =
            parse_invite_code("  `opvs://join/opvs-ab12-cd34#abc_DEF-123` \n").unwrap();
        assert_eq!(room, "OPVS-AB12-CD34");
        assert_eq!(key, "abc_DEF-123");
    }
}
