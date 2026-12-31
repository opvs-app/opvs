use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use mod_party::{
    default_ice_servers, filter_webrtc_ice_servers, IncomingRtcSignal, RtcChannel, RtcSignalPayload,
};
use opvs_core::IceServerConfig;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{info, warn};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

use crate::audio_io::{AudioShared, CapturedVoiceFrame};
use crate::codec::{decode_packet, encode_packet, PACKET_SAMPLES};

const MAX_ICE_RESTART_ATTEMPTS: u8 = 4;
const MAX_EARLY_ICE_PER_PEER: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingVoiceSignal {
    pub target_peer_id: String,
    pub payload: RtcSignalPayload,
}

enum MeshCmd {
    SyncPeers(Vec<String>),
    UpdateIceServers {
        servers: Vec<IceServerConfig>,
        restart_active: bool,
    },
    IncomingSignal(IncomingRtcSignal),
    AudioPacket(Bytes),
    PeerChannelOpen {
        peer_id: String,
        conn_gen: u64,
        dc: Arc<RTCDataChannel>,
    },
    PeerConnected {
        peer_id: String,
        conn_gen: u64,
    },
    PeerRouteDetected {
        peer_id: String,
        conn_gen: u64,
        is_relay: bool,
    },
    PeerIceRetry {
        peer_id: String,
        conn_gen: u64,
    },
    PeerClosed {
        peer_id: String,
        conn_gen: u64,
    },
    Shutdown,
}

struct PeerSlot {
    conn_gen: u64,
    pc: Arc<RTCPeerConnection>,
    dc: Option<Arc<RTCDataChannel>>,
    writer_tx: Option<mpsc::Sender<Bytes>>,
    remote_desc_set: bool,
    pending_ice: Vec<RTCIceCandidateInit>,
    ice_attempts: u8,
    is_relay: bool,
}

struct MeshRuntime {
    cmd_tx: UnboundedSender<MeshCmd>,
    thread: Option<JoinHandle<()>>,
}

struct MeshInner {
    runtime: Option<MeshRuntime>,
    ice_servers: Vec<IceServerConfig>,
}

/// Управляет P2P WebRTC-подключениями (DataChannel Mesh) для голоса в комнате.
#[derive(Clone)]
pub struct VoiceMesh {
    inner: Arc<Mutex<MeshInner>>,
    shared_audio: Arc<AudioShared>,
    out_signals: Arc<Mutex<VecDeque<OutgoingVoiceSignal>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

impl VoiceMesh {
    pub fn new(shared_audio: Arc<AudioShared>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MeshInner {
                runtime: None,
                ice_servers: default_ice_servers(),
            })),
            shared_audio,
            out_signals: Arc::new(Mutex::new(VecDeque::new())),
            connected_peers: Arc::new(AtomicUsize::new(0)),
            using_relay: Arc::new(AtomicBool::new(false)),
            active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn connected_peers(&self) -> usize {
        self.connected_peers.load(Ordering::Relaxed)
    }

    pub fn is_using_relay(&self) -> bool {
        self.using_relay.load(Ordering::Relaxed)
    }

    /// Обновляет список STUN/TURN серверов; при `restart_active` пересобирает активные соединения.
    pub fn set_ice_servers(&self, servers: Vec<IceServerConfig>, restart_active: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.ice_servers = servers.clone();
        if let Some(rt) = inner.runtime.as_ref() {
            let _ = rt.cmd_tx.send(MeshCmd::UpdateIceServers {
                servers,
                restart_active,
            });
        }
    }

    pub fn start(&self, local_peer_id: String, initial_peers: Vec<String>) -> Result<()> {
        self.stop();

        let ice_servers = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ice_servers
            .clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<MeshCmd>();
        let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<CapturedVoiceFrame>(32);
        self.shared_audio.set_tx_channel(Some(frame_tx));

        // Лёгкий мост: собирает по два 10 мс фрейма (20 мс) и кодирует в IMA-ADPCM
        let audio_cmd_tx = cmd_tx.clone();
        thread::Builder::new()
            .name("opvs-voice-enc".into())
            .spawn(move || {
                let mut accum = Vec::with_capacity(PACKET_SAMPLES * 2);
                let mut speaking_any = false;
                let mut seq: u16 = 0;

                while let Ok(frame) = frame_rx.recv() {
                    accum.extend_from_slice(&frame.samples);
                    speaking_any |= frame.speaking;

                    while accum.len() >= PACKET_SAMPLES {
                        let pkt = encode_packet(seq, &accum[..PACKET_SAMPLES], speaking_any);
                        accum.drain(..PACKET_SAMPLES);
                        seq = seq.wrapping_add(1);
                        speaking_any = false;
                        if audio_cmd_tx
                            .send(MeshCmd::AudioPacket(Bytes::from(pkt)))
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            })
            .map_err(|e| {
                self.shared_audio.set_tx_channel(None);
                anyhow!("Не удалось запустить поток кодировщика голоса: {e}")
            })?;

        let shared_audio = Arc::clone(&self.shared_audio);
        let out_signals = Arc::clone(&self.out_signals);
        let connected_peers = Arc::clone(&self.connected_peers);
        let using_relay = Arc::clone(&self.using_relay);
        let actor_tx = cmd_tx.clone();

        let handle = thread::Builder::new()
            .name("opvs-voice-rtc".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        warn!("mod-voice: не удалось создать Tokio runtime для WebRTC: {err}");
                        return;
                    }
                };

                rt.block_on(run_mesh_actor(
                    local_peer_id,
                    initial_peers,
                    ice_servers,
                    actor_tx,
                    cmd_rx,
                    shared_audio,
                    out_signals,
                    connected_peers,
                    using_relay,
                ));
            })
            .map_err(|e| {
                self.shared_audio.set_tx_channel(None);
                anyhow!("Не удалось запустить поток WebRTC Voice Mesh: {e}")
            })?;

        self.active.store(true, Ordering::Relaxed);
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).runtime = Some(MeshRuntime {
            cmd_tx,
            thread: Some(handle),
        });
        info!("mod-voice: P2P WebRTC Voice Mesh запущен");
        Ok(())
    }

    pub fn sync_peers(&self, peer_ids: Vec<String>) {
        if let Some(rt) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .as_ref()
        {
            let _ = rt.cmd_tx.send(MeshCmd::SyncPeers(peer_ids));
        }
    }

    pub fn handle_signal(&self, sig: IncomingRtcSignal) {
        if !self.is_active() {
            return;
        }
        let is_voice = matches!(
            sig.payload,
            RtcSignalPayload::Offer {
                channel: RtcChannel::Voice,
                ..
            } | RtcSignalPayload::Answer {
                channel: RtcChannel::Voice,
                ..
            } | RtcSignalPayload::IceCandidate {
                channel: RtcChannel::Voice,
                ..
            } | RtcSignalPayload::Hangup {
                channel: RtcChannel::Voice,
            }
        );
        if !is_voice {
            return;
        }
        if let Some(rt) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .as_ref()
        {
            let _ = rt.cmd_tx.send(MeshCmd::IncomingSignal(sig));
        }
    }

    pub fn drain_outgoing_signals(&self) -> Vec<OutgoingVoiceSignal> {
        let mut q = self.out_signals.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    }

    pub fn stop(&self) {
        self.active.store(false, Ordering::Relaxed);
        self.shared_audio.set_tx_channel(None);
        let runtime = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .take();
        if let Some(mut rt) = runtime {
            let _ = rt.cmd_tx.send(MeshCmd::Shutdown);
            if let Some(h) = rt.thread.take() {
                let _ = h.join();
            }
        }
        self.connected_peers.store(0, Ordering::Relaxed);
        self.using_relay.store(false, Ordering::Relaxed);
        self.shared_audio.clear_all_playback();
    }
}

fn push_signal(
    out_signals: &Arc<Mutex<VecDeque<OutgoingVoiceSignal>>>,
    target_peer_id: &str,
    payload: RtcSignalPayload,
) {
    out_signals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(OutgoingVoiceSignal {
            target_peer_id: target_peer_id.to_string(),
            payload,
        });
}

fn recount_open_peers(
    peers: &HashMap<String, PeerSlot>,
    counter: &Arc<AtomicUsize>,
    using_relay: &Arc<AtomicBool>,
) {
    let mut open = 0usize;
    let mut any_relay = false;
    for slot in peers.values() {
        let is_open = slot
            .dc
            .as_ref()
            .map(|dc| dc.ready_state() == RTCDataChannelState::Open)
            .unwrap_or(false);
        if is_open {
            open += 1;
            any_relay |= slot.is_relay;
        }
    }
    counter.store(open, Ordering::Relaxed);
    using_relay.store(any_relay, Ordering::Relaxed);
}

fn build_rtc_config(servers: &[IceServerConfig]) -> RTCConfiguration {
    let filtered = filter_webrtc_ice_servers(servers);
    let ice_servers = filtered
        .into_iter()
        .map(|s| {
            let mut srv = RTCIceServer {
                urls: s.urls,
                ..Default::default()
            };
            if let Some(u) = s.username {
                srv.username = u;
            }
            if let Some(c) = s.credential {
                srv.credential = c;
            }
            srv
        })
        .collect();
    RTCConfiguration {
        ice_servers,
        ..Default::default()
    }
}

fn spawn_dc_writer(dc: Arc<RTCDataChannel>) -> mpsc::Sender<Bytes> {
    let (tx, mut rx) = mpsc::channel::<Bytes>(32);
    tokio::spawn(async move {
        while let Some(data) = rx.recv().await {
            if dc.ready_state() != RTCDataChannelState::Open {
                break;
            }
            if dc.send(&data).await.is_err() {
                break;
            }
        }
    });
    tx
}

async fn detect_is_relay(pc: &RTCPeerConnection) -> bool {
    let sctp = pc.sctp();
    let dtls = sctp.transport();
    let ice = dtls.ice_transport();
    if let Some(pair) = ice.get_selected_candidate_pair().await {
        return format!("{pair:?}").contains("typ: Relay");
    }
    false
}

fn spawn_route_probe(
    peer_id: String,
    conn_gen: u64,
    pc: Arc<RTCPeerConnection>,
    cmd_tx: UnboundedSender<MeshCmd>,
) {
    tokio::spawn(async move {
        let is_relay = detect_is_relay(&pc).await;
        let _ = cmd_tx.send(MeshCmd::PeerRouteDetected {
            peer_id,
            conn_gen,
            is_relay,
        });
    });
}

fn attach_data_channel_handlers(
    peer_id: String,
    conn_gen: u64,
    dc: Arc<RTCDataChannel>,
    cmd_tx: UnboundedSender<MeshCmd>,
    shared_audio: Arc<AudioShared>,
) {
    if dc.ready_state() == RTCDataChannelState::Open {
        info!(peer = %peer_id, "mod-voice: P2P голосовой канал уже открыт");
        let _ = cmd_tx.send(MeshCmd::PeerChannelOpen {
            peer_id: peer_id.clone(),
            conn_gen,
            dc: Arc::clone(&dc),
        });
    } else {
        let pid_open = peer_id.clone();
        let dc_weak = Arc::downgrade(&dc);
        let tx_open = cmd_tx.clone();
        dc.on_open(Box::new(move || {
            let pid = pid_open.clone();
            let dc_weak = dc_weak.clone();
            let tx = tx_open.clone();
            Box::pin(async move {
                if let Some(dc) = dc_weak.upgrade() {
                    info!(peer = %pid, "mod-voice: P2P голосовой канал открыт");
                    let _ = tx.send(MeshCmd::PeerChannelOpen {
                        peer_id: pid,
                        conn_gen,
                        dc,
                    });
                }
            })
        }));
    }

    let pid_close = peer_id.clone();
    let tx_close = cmd_tx.clone();
    dc.on_close(Box::new(move || {
        let pid = pid_close.clone();
        let tx = tx_close.clone();
        Box::pin(async move {
            let _ = tx.send(MeshCmd::PeerClosed {
                peer_id: pid,
                conn_gen,
            });
        })
    }));

    let pid_msg = peer_id;
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let pid = pid_msg.clone();
        let audio = Arc::clone(&shared_audio);
        Box::pin(async move {
            if let Ok(decoded) = decode_packet(msg.data.as_ref()) {
                audio.push_peer_audio_48k(&pid, &decoded.samples, decoded.speaking);
            }
        })
    }));
}

async fn create_peer_connection(
    peer_id: &str,
    conn_gen: u64,
    ice_servers: &[IceServerConfig],
    cmd_tx: &UnboundedSender<MeshCmd>,
    shared_audio: &Arc<AudioShared>,
    out_signals: &Arc<Mutex<VecDeque<OutgoingVoiceSignal>>>,
) -> Result<Arc<RTCPeerConnection>> {
    let api = APIBuilder::new().build();
    let pc = Arc::new(
        api.new_peer_connection(build_rtc_config(ice_servers))
            .await?,
    );

    let pid_ice = peer_id.to_string();
    let sig_ice = Arc::clone(out_signals);
    pc.on_ice_candidate(Box::new(move |cand: Option<RTCIceCandidate>| {
        let pid = pid_ice.clone();
        let out = Arc::clone(&sig_ice);
        Box::pin(async move {
            if let Some(c) = cand {
                if let Ok(json) = c.to_json() {
                    push_signal(
                        &out,
                        &pid,
                        RtcSignalPayload::IceCandidate {
                            channel: RtcChannel::Voice,
                            candidate: json.candidate,
                            sdp_mid: json.sdp_mid,
                            sdp_mline_index: json.sdp_mline_index,
                        },
                    );
                }
            }
        })
    }));

    let pid_ice_st = peer_id.to_string();
    let tx_ice_st = cmd_tx.clone();
    let pc_weak = Arc::downgrade(&pc);
    pc.on_ice_connection_state_change(Box::new(move |state: RTCIceConnectionState| {
        let pid = pid_ice_st.clone();
        let tx = tx_ice_st.clone();
        let pc_weak = pc_weak.clone();
        Box::pin(async move {
            match state {
                RTCIceConnectionState::Connected | RTCIceConnectionState::Completed => {
                    let _ = tx.send(MeshCmd::PeerConnected {
                        peer_id: pid,
                        conn_gen,
                    });
                }
                RTCIceConnectionState::Failed | RTCIceConnectionState::Disconnected => {
                    let delay = if state == RTCIceConnectionState::Failed {
                        Duration::from_millis(300)
                    } else {
                        Duration::from_secs(4)
                    };
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let Some(pc) = pc_weak.upgrade() else { return };
                        if pc.connection_state() == RTCPeerConnectionState::Closed {
                            return;
                        }
                        if matches!(
                            pc.ice_connection_state(),
                            RTCIceConnectionState::Failed | RTCIceConnectionState::Disconnected
                        ) {
                            let _ = tx.send(MeshCmd::PeerIceRetry {
                                peer_id: pid,
                                conn_gen,
                            });
                        }
                    });
                }
                _ => {}
            }
        })
    }));

    let pid_state = peer_id.to_string();
    let tx_state = cmd_tx.clone();
    pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
        let pid = pid_state.clone();
        let tx = tx_state.clone();
        Box::pin(async move {
            match state {
                RTCPeerConnectionState::Connected => {
                    let _ = tx.send(MeshCmd::PeerConnected {
                        peer_id: pid,
                        conn_gen,
                    });
                }
                RTCPeerConnectionState::Closed => {
                    let _ = tx.send(MeshCmd::PeerClosed {
                        peer_id: pid,
                        conn_gen,
                    });
                }
                _ => {}
            }
        })
    }));

    let pid_dc = peer_id.to_string();
    let tx_dc = cmd_tx.clone();
    let audio_dc = Arc::clone(shared_audio);
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let pid = pid_dc.clone();
        let tx = tx_dc.clone();
        let audio = Arc::clone(&audio_dc);
        Box::pin(async move {
            attach_data_channel_handlers(pid, conn_gen, dc, tx, audio);
        })
    }));

    Ok(pc)
}

#[allow(clippy::too_many_arguments)]
async fn initiate_offer(
    peer_id: &str,
    conn_gen: u64,
    ice_attempts: u8,
    ice_servers: &[IceServerConfig],
    peers: &mut HashMap<String, PeerSlot>,
    cmd_tx: &UnboundedSender<MeshCmd>,
    shared_audio: &Arc<AudioShared>,
    out_signals: &Arc<Mutex<VecDeque<OutgoingVoiceSignal>>>,
) {
    let pc = match create_peer_connection(
        peer_id,
        conn_gen,
        ice_servers,
        cmd_tx,
        shared_audio,
        out_signals,
    )
    .await
    {
        Ok(pc) => pc,
        Err(err) => {
            warn!(peer = %peer_id, "mod-voice: ошибка создания RTCPeerConnection: {err}");
            return;
        }
    };

    let dc_init = RTCDataChannelInit {
        ordered: Some(false),
        max_retransmits: Some(0),
        ..Default::default()
    };
    let dc = match pc.create_data_channel("opvs-voice", Some(dc_init)).await {
        Ok(dc) => dc,
        Err(err) => {
            warn!(peer = %peer_id, "mod-voice: ошибка создания DataChannel: {err}");
            let _ = pc.close().await;
            return;
        }
    };

    attach_data_channel_handlers(
        peer_id.to_string(),
        conn_gen,
        Arc::clone(&dc),
        cmd_tx.clone(),
        Arc::clone(shared_audio),
    );

    let offer = match pc.create_offer(None).await {
        Ok(o) => o,
        Err(err) => {
            warn!(peer = %peer_id, "mod-voice: ошибка create_offer: {err}");
            let _ = pc.close().await;
            return;
        }
    };

    if let Err(err) = pc.set_local_description(offer.clone()).await {
        warn!(peer = %peer_id, "mod-voice: ошибка set_local_description(offer): {err}");
        let _ = pc.close().await;
        return;
    }

    push_signal(
        out_signals,
        peer_id,
        RtcSignalPayload::Offer {
            channel: RtcChannel::Voice,
            sdp: offer.sdp.clone(),
        },
    );

    if let Some(old) = peers.insert(
        peer_id.to_string(),
        PeerSlot {
            conn_gen,
            pc,
            dc: Some(dc),
            writer_tx: None,
            remote_desc_set: false,
            pending_ice: Vec::new(),
            ice_attempts,
            is_relay: false,
        },
    ) {
        let _ = old.pc.close().await;
    }
}

async fn flush_pending_ice(slot: &mut PeerSlot) {
    let drained: Vec<_> = std::mem::take(&mut slot.pending_ice);
    for cand in drained {
        if let Err(err) = slot.pc.add_ice_candidate(cand).await {
            warn!("mod-voice: ошибка add_ice_candidate (queue): {err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_mesh_actor(
    local_peer_id: String,
    initial_peers: Vec<String>,
    mut ice_servers: Vec<IceServerConfig>,
    cmd_tx: UnboundedSender<MeshCmd>,
    mut cmd_rx: UnboundedReceiver<MeshCmd>,
    shared_audio: Arc<AudioShared>,
    out_signals: Arc<Mutex<VecDeque<OutgoingVoiceSignal>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
) {
    let mut peers: HashMap<String, PeerSlot> = HashMap::new();
    let mut early_ice: HashMap<String, Vec<RTCIceCandidateInit>> = HashMap::new();
    let mut known_peers: HashSet<String> = initial_peers
        .iter()
        .filter(|id| *id != &local_peer_id)
        .cloned()
        .collect();
    let mut next_conn_gen: u64 = 1;

    for pid in &known_peers {
        if local_peer_id < *pid && !peers.contains_key(pid) {
            let gen = next_conn_gen;
            next_conn_gen = next_conn_gen.wrapping_add(1);
            initiate_offer(
                pid,
                gen,
                0,
                &ice_servers,
                &mut peers,
                &cmd_tx,
                &shared_audio,
                &out_signals,
            )
            .await;
        }
    }

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            MeshCmd::SyncPeers(active_list) => {
                let wanted: HashSet<String> = active_list
                    .into_iter()
                    .filter(|id| id != &local_peer_id)
                    .collect();
                known_peers = wanted.clone();

                let stale: Vec<String> = peers
                    .keys()
                    .filter(|id| !wanted.contains(*id))
                    .cloned()
                    .collect();
                for pid in stale {
                    if let Some(slot) = peers.remove(&pid) {
                        let _ = slot.pc.close().await;
                    }
                    shared_audio.clear_peer(&pid);
                }

                for pid in wanted {
                    if local_peer_id < pid && !peers.contains_key(&pid) {
                        let gen = next_conn_gen;
                        next_conn_gen = next_conn_gen.wrapping_add(1);
                        initiate_offer(
                            &pid,
                            gen,
                            0,
                            &ice_servers,
                            &mut peers,
                            &cmd_tx,
                            &shared_audio,
                            &out_signals,
                        )
                        .await;
                    }
                }
                recount_open_peers(&peers, &connected_peers, &using_relay);
            }

            MeshCmd::UpdateIceServers {
                servers,
                restart_active,
            } => {
                ice_servers = servers;
                if !restart_active {
                    continue;
                }
                info!(
                    servers = ice_servers.len(),
                    "mod-voice: обновлён ICE/TURN пул — пересборка голосовых соединений"
                );
                let mut reconnect_ids: HashSet<String> = known_peers.clone();
                reconnect_ids.extend(peers.keys().cloned());
                for (_, slot) in peers.drain() {
                    let _ = slot.pc.close().await;
                }
                recount_open_peers(&peers, &connected_peers, &using_relay);

                for pid in reconnect_ids {
                    if local_peer_id < pid {
                        let gen = next_conn_gen;
                        next_conn_gen = next_conn_gen.wrapping_add(1);
                        initiate_offer(
                            &pid,
                            gen,
                            0,
                            &ice_servers,
                            &mut peers,
                            &cmd_tx,
                            &shared_audio,
                            &out_signals,
                        )
                        .await;
                    }
                }
            }

            MeshCmd::IncomingSignal(sig) => {
                let from = sig.from_peer_id;
                if from == local_peer_id {
                    continue;
                }

                match sig.payload {
                    RtcSignalPayload::Offer { sdp, .. } => {
                        known_peers.insert(from.clone());

                        // Принимаем новый Offer от инициатора (поддерживает ICE-рестарт и смену TURN)
                        if let Some(old) = peers.remove(&from) {
                            let _ = old.pc.close().await;
                        }

                        let gen = next_conn_gen;
                        next_conn_gen = next_conn_gen.wrapping_add(1);
                        let pc = match create_peer_connection(
                            &from,
                            gen,
                            &ice_servers,
                            &cmd_tx,
                            &shared_audio,
                            &out_signals,
                        )
                        .await
                        {
                            Ok(pc) => pc,
                            Err(err) => {
                                warn!(peer = %from, "mod-voice: ошибка PC на Offer: {err}");
                                continue;
                            }
                        };

                        let remote_desc = match RTCSessionDescription::offer(sdp) {
                            Ok(d) => d,
                            Err(err) => {
                                warn!(peer = %from, "mod-voice: битый SDP Offer: {err}");
                                let _ = pc.close().await;
                                continue;
                            }
                        };
                        if let Err(err) = pc.set_remote_description(remote_desc).await {
                            warn!(peer = %from, "mod-voice: set_remote_description(offer): {err}");
                            let _ = pc.close().await;
                            continue;
                        }

                        let answer = match pc.create_answer(None).await {
                            Ok(a) => a,
                            Err(err) => {
                                warn!(peer = %from, "mod-voice: create_answer: {err}");
                                let _ = pc.close().await;
                                continue;
                            }
                        };
                        if let Err(err) = pc.set_local_description(answer.clone()).await {
                            warn!(peer = %from, "mod-voice: set_local_description(answer): {err}");
                            let _ = pc.close().await;
                            continue;
                        }

                        push_signal(
                            &out_signals,
                            &from,
                            RtcSignalPayload::Answer {
                                channel: RtcChannel::Voice,
                                sdp: answer.sdp,
                            },
                        );

                        if let Some(buffered) = early_ice.remove(&from) {
                            for cand in buffered {
                                let _ = pc.add_ice_candidate(cand).await;
                            }
                        }

                        peers.insert(
                            from,
                            PeerSlot {
                                conn_gen: gen,
                                pc,
                                dc: None,
                                writer_tx: None,
                                remote_desc_set: true,
                                pending_ice: Vec::new(),
                                ice_attempts: 0,
                                is_relay: false,
                            },
                        );
                        recount_open_peers(&peers, &connected_peers, &using_relay);
                    }

                    RtcSignalPayload::Answer { sdp, .. } => {
                        if let Some(slot) = peers.get_mut(&from) {
                            if slot.remote_desc_set {
                                continue;
                            }
                            if let Ok(desc) = RTCSessionDescription::answer(sdp) {
                                if slot.pc.set_remote_description(desc).await.is_ok() {
                                    slot.remote_desc_set = true;
                                    flush_pending_ice(slot).await;
                                }
                            }
                        }
                    }

                    RtcSignalPayload::IceCandidate {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                        ..
                    } => {
                        let init = RTCIceCandidateInit {
                            candidate,
                            sdp_mid,
                            sdp_mline_index,
                            ..Default::default()
                        };
                        if let Some(slot) = peers.get_mut(&from) {
                            if slot.remote_desc_set {
                                if let Err(err) = slot.pc.add_ice_candidate(init).await {
                                    warn!(peer = %from, "mod-voice: add_ice_candidate: {err}");
                                }
                            } else {
                                slot.pending_ice.push(init);
                            }
                        } else {
                            let q = early_ice.entry(from).or_default();
                            if q.len() < MAX_EARLY_ICE_PER_PEER {
                                q.push(init);
                            }
                        }
                    }

                    RtcSignalPayload::Hangup { .. } => {
                        known_peers.remove(&from);
                        early_ice.remove(&from);
                        if let Some(slot) = peers.remove(&from) {
                            let _ = slot.pc.close().await;
                        }
                        shared_audio.clear_peer(&from);
                        recount_open_peers(&peers, &connected_peers, &using_relay);
                    }
                }
            }

            MeshCmd::PeerChannelOpen {
                peer_id,
                conn_gen,
                dc,
            } => {
                if let Some(slot) = peers.get_mut(&peer_id) {
                    if slot.conn_gen == conn_gen {
                        slot.writer_tx = Some(spawn_dc_writer(Arc::clone(&dc)));
                        slot.dc = Some(dc);
                        slot.ice_attempts = 0;
                        spawn_route_probe(
                            peer_id.clone(),
                            conn_gen,
                            Arc::clone(&slot.pc),
                            cmd_tx.clone(),
                        );
                    }
                }
                recount_open_peers(&peers, &connected_peers, &using_relay);
            }

            MeshCmd::PeerConnected { peer_id, conn_gen } => {
                if let Some(slot) = peers.get_mut(&peer_id) {
                    if slot.conn_gen == conn_gen {
                        slot.ice_attempts = 0;
                        spawn_route_probe(
                            peer_id.clone(),
                            conn_gen,
                            Arc::clone(&slot.pc),
                            cmd_tx.clone(),
                        );
                    }
                }
            }

            MeshCmd::PeerRouteDetected {
                peer_id,
                conn_gen,
                is_relay,
            } => {
                if let Some(slot) = peers.get_mut(&peer_id) {
                    if slot.conn_gen == conn_gen && slot.is_relay != is_relay {
                        slot.is_relay = is_relay;
                        info!(
                            peer = %peer_id,
                            route = if is_relay { "TURN" } else { "P2P" },
                            "mod-voice: определён маршрут голосового канала"
                        );
                    }
                }
                recount_open_peers(&peers, &connected_peers, &using_relay);
            }

            MeshCmd::PeerIceRetry { peer_id, conn_gen } => {
                let next_attempt = peers
                    .get(&peer_id)
                    .filter(|s| s.conn_gen == conn_gen)
                    .map(|s| s.ice_attempts);
                let Some(prev_attempts) = next_attempt else {
                    continue;
                };
                if prev_attempts >= MAX_ICE_RESTART_ATTEMPTS {
                    warn!(peer = %peer_id, "mod-voice: исчерпаны попытки ICE-рестарта");
                    if let Some(slot) = peers.remove(&peer_id) {
                        let _ = slot.pc.close().await;
                    }
                    shared_audio.clear_peer(&peer_id);
                    recount_open_peers(&peers, &connected_peers, &using_relay);
                    continue;
                }
                if local_peer_id < peer_id {
                    let attempt = prev_attempts + 1;
                    warn!(
                        peer = %peer_id,
                        attempt,
                        "mod-voice: ICE-рестарт голосового соединения"
                    );
                    let gen = next_conn_gen;
                    next_conn_gen = next_conn_gen.wrapping_add(1);
                    initiate_offer(
                        &peer_id,
                        gen,
                        attempt,
                        &ice_servers,
                        &mut peers,
                        &cmd_tx,
                        &shared_audio,
                        &out_signals,
                    )
                    .await;
                    recount_open_peers(&peers, &connected_peers, &using_relay);
                }
            }

            MeshCmd::PeerClosed { peer_id, conn_gen } => {
                let matches = peers
                    .get(&peer_id)
                    .map(|s| s.conn_gen == conn_gen)
                    .unwrap_or(false);
                if matches {
                    if let Some(slot) = peers.remove(&peer_id) {
                        let _ = slot.pc.close().await;
                    }
                    shared_audio.clear_peer(&peer_id);
                    recount_open_peers(&peers, &connected_peers, &using_relay);
                }
            }

            MeshCmd::AudioPacket(pkt) => {
                for slot in peers.values() {
                    if let Some(tx) = slot.writer_tx.as_ref() {
                        let _ = tx.try_send(pkt.clone());
                    }
                }
            }

            MeshCmd::Shutdown => {
                for (pid, slot) in peers.drain() {
                    push_signal(
                        &out_signals,
                        &pid,
                        RtcSignalPayload::Hangup {
                            channel: RtcChannel::Voice,
                        },
                    );
                    let _ = slot.pc.close().await;
                }
                connected_peers.store(0, Ordering::Relaxed);
                using_relay.store(false, Ordering::Relaxed);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::VOICE_FRAME_SIZE;
    use std::time::{Duration, Instant};

    #[test]
    fn build_rtc_config_maps_stun_and_turn_credentials() {
        let defaults = default_ice_servers();
        let cfg = build_rtc_config(&defaults);
        assert_eq!(cfg.ice_servers.len(), defaults.len());
        assert!(cfg.ice_servers[0].username.is_empty());
        assert_eq!(cfg.ice_servers[2].username, "openrelayproject");
        assert_eq!(cfg.ice_servers[2].credential, "openrelayproject");
    }

    #[test]
    fn webrtc_mesh_connects_two_peers_and_transfers_voice_audio() {
        let audio_a = Arc::new(AudioShared::default());
        let audio_b = Arc::new(AudioShared::default());
        let mesh_a = VoiceMesh::new(Arc::clone(&audio_a));
        let mesh_b = VoiceMesh::new(Arc::clone(&audio_b));

        // В локальном юнит-тесте работаем без внешних STUN/TURN, чтобы не зависеть от сети
        mesh_a.set_ice_servers(Vec::new(), false);
        mesh_b.set_ice_servers(Vec::new(), false);

        mesh_a
            .start("peer-a".into(), vec!["peer-b".into()])
            .unwrap();
        mesh_b
            .start("peer-b".into(), vec!["peer-a".into()])
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut connected = false;
        let mut sent_audio = false;
        let mut received_audio = false;

        while Instant::now() < deadline {
            for sig in mesh_a.drain_outgoing_signals() {
                mesh_b.handle_signal(IncomingRtcSignal {
                    from_peer_id: "peer-a".into(),
                    payload: sig.payload,
                });
            }
            for sig in mesh_b.drain_outgoing_signals() {
                mesh_a.handle_signal(IncomingRtcSignal {
                    from_peer_id: "peer-b".into(),
                    payload: sig.payload,
                });
            }

            if mesh_a.connected_peers() == 1 && mesh_b.connected_peers() == 1 {
                connected = true;
                if !sent_audio {
                    let mut frame = [0.0f32; VOICE_FRAME_SIZE];
                    for (i, s) in frame.iter_mut().enumerate() {
                        *s = ((i as f32) * 0.08).sin() * 0.5;
                    }
                    if let Some(tx) = audio_a.tx_frames.lock().unwrap().as_ref() {
                        // Два 10 мс фрейма = один 20 мс пакет ADPCM
                        let _ = tx.send(CapturedVoiceFrame {
                            samples: frame,
                            speaking: true,
                        });
                        let _ = tx.send(CapturedVoiceFrame {
                            samples: frame,
                            speaking: true,
                        });
                        sent_audio = true;
                    }
                }
                if audio_b.is_remote_speaking() && !audio_b.peer_rings.lock().unwrap().is_empty() {
                    received_audio = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }

        mesh_a.stop();
        mesh_b.stop();

        assert!(connected, "WebRTC P2P DataChannel не успел соединиться");
        assert!(received_audio, "Голосовой пакет не дошёл до второго пира");
    }
}
