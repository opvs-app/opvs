use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use opvs_core::IceServerConfig;
use serde::{Deserialize, Serialize};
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

use crate::protocol::{EncryptedEnvelope, IncomingRtcSignal, RtcChannel, RtcSignalPayload};
use crate::turn::{default_ice_servers, filter_webrtc_ice_servers};

const MAX_ICE_RESTART_ATTEMPTS: u8 = 4;
const MAX_EARLY_ICE_PER_PEER: usize = 64;
const MAX_VALID_RTT_MS: u64 = 60_000;
const PING_INTERVAL_MS: u64 = 1_500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingPartySignal {
    pub target_peer_id: String,
    pub payload: RtcSignalPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
enum DcFrame {
    Env { env: EncryptedEnvelope },
    Ping { sent_ms: u64 },
    Pong { sent_ms: u64 },
}

enum MeshCmd {
    SyncPeers(Vec<String>),
    UpdateIceServers {
        servers: Vec<IceServerConfig>,
        restart_active: bool,
    },
    IncomingSignal(IncomingRtcSignal),
    SendToPeer {
        peer_id: String,
        frame: Bytes,
    },
    Broadcast {
        frame: Bytes,
    },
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

/// Постоянный P2P WebRTC DataChannel Mesh для комнаты (`RtcChannel::Party`):
/// переносит Syncplay, чат и прямой Ping/Pong (~1 мс на локалке) мимо облачного WSS.
#[derive(Clone)]
pub struct PartyMesh {
    inner: Arc<Mutex<MeshInner>>,
    out_signals: Arc<Mutex<VecDeque<OutgoingPartySignal>>>,
    incoming_envs: Arc<Mutex<VecDeque<EncryptedEnvelope>>>,
    open_peers: Arc<Mutex<HashSet<String>>>,
    peer_rtts: Arc<Mutex<HashMap<String, u32>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

impl Default for PartyMesh {
    fn default() -> Self {
        Self::new()
    }
}

impl PartyMesh {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MeshInner {
                runtime: None,
                ice_servers: default_ice_servers(),
            })),
            out_signals: Arc::new(Mutex::new(VecDeque::new())),
            incoming_envs: Arc::new(Mutex::new(VecDeque::new())),
            open_peers: Arc::new(Mutex::new(HashSet::new())),
            peer_rtts: Arc::new(Mutex::new(HashMap::new())),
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

    pub fn peer_rtts(&self) -> HashMap<String, u32> {
        self.peer_rtts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn worst_rtt_ms(&self) -> Option<u32> {
        self.peer_rtts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .copied()
            .max()
    }

    pub fn has_open_peer(&self, peer_id: &str) -> bool {
        self.open_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(peer_id)
    }

    pub fn all_peers_open(&self, remote_peer_ids: &[String]) -> bool {
        if remote_peer_ids.is_empty() {
            return false;
        }
        let open = self.open_peers.lock().unwrap_or_else(|e| e.into_inner());
        remote_peer_ids.iter().all(|id| open.contains(id))
    }

    /// Обновляет STUN/TURN пул; при `restart_active` пересобирает активные P2P-каналы комнаты.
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

        let out_signals = Arc::clone(&self.out_signals);
        let incoming_envs = Arc::clone(&self.incoming_envs);
        let open_peers = Arc::clone(&self.open_peers);
        let peer_rtts = Arc::clone(&self.peer_rtts);
        let connected_peers = Arc::clone(&self.connected_peers);
        let using_relay = Arc::clone(&self.using_relay);
        let actor_tx = cmd_tx.clone();

        let handle = thread::Builder::new()
            .name("opvs-party-rtc".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        warn!("mod-party: не удалось создать Tokio runtime для PartyMesh: {err}");
                        return;
                    }
                };

                rt.block_on(run_party_mesh_actor(
                    local_peer_id,
                    initial_peers,
                    ice_servers,
                    actor_tx,
                    cmd_rx,
                    out_signals,
                    incoming_envs,
                    open_peers,
                    peer_rtts,
                    connected_peers,
                    using_relay,
                ));
            })
            .map_err(|e| anyhow!("Не удалось запустить поток WebRTC PartyMesh: {e}"))?;

        self.active.store(true, Ordering::Relaxed);
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).runtime = Some(MeshRuntime {
            cmd_tx,
            thread: Some(handle),
        });
        info!("mod-party: P2P WebRTC PartyMesh запущен");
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

    /// Отправляет конверт конкретному пиру по P2P, если канал открыт. Возвращает `false`, если нужен WSS.
    pub fn send_to_peer(&self, peer_id: &str, env: &EncryptedEnvelope) -> bool {
        if !self.is_active() || !self.has_open_peer(peer_id) {
            return false;
        }
        let Ok(raw) = serde_json::to_vec(&DcFrame::Env { env: env.clone() }) else {
            return false;
        };
        if let Some(rt) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .as_ref()
        {
            return rt
                .cmd_tx
                .send(MeshCmd::SendToPeer {
                    peer_id: peer_id.to_string(),
                    frame: Bytes::from(raw),
                })
                .is_ok();
        }
        false
    }

    /// Отправляет конверт всем удалённым пирам по P2P, ТОЛЬКО если у всех открыт P2P-канал.
    /// Иначе возвращает `false`, чтобы отправитель использовал WSS без дублей.
    pub fn send_broadcast(&self, env: &EncryptedEnvelope, remote_peer_ids: &[String]) -> bool {
        if !self.is_active() || !self.all_peers_open(remote_peer_ids) {
            return false;
        }
        let Ok(raw) = serde_json::to_vec(&DcFrame::Env { env: env.clone() }) else {
            return false;
        };
        if let Some(rt) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .as_ref()
        {
            return rt
                .cmd_tx
                .send(MeshCmd::Broadcast {
                    frame: Bytes::from(raw),
                })
                .is_ok();
        }
        false
    }

    pub fn handle_signal(&self, sig: IncomingRtcSignal) {
        if !self.is_active() {
            return;
        }
        let is_party = matches!(
            sig.payload,
            RtcSignalPayload::Offer {
                channel: RtcChannel::Party,
                ..
            } | RtcSignalPayload::Answer {
                channel: RtcChannel::Party,
                ..
            } | RtcSignalPayload::IceCandidate {
                channel: RtcChannel::Party,
                ..
            } | RtcSignalPayload::Hangup {
                channel: RtcChannel::Party,
            }
        );
        if !is_party {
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

    pub fn drain_outgoing_signals(&self) -> Vec<OutgoingPartySignal> {
        self.out_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn drain_incoming(&self) -> Vec<EncryptedEnvelope> {
        self.incoming_envs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn stop(&self) {
        self.active.store(false, Ordering::Relaxed);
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
        self.open_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.peer_rtts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.incoming_envs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

fn push_signal(
    out_signals: &Arc<Mutex<VecDeque<OutgoingPartySignal>>>,
    target_peer_id: &str,
    payload: RtcSignalPayload,
) {
    out_signals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(OutgoingPartySignal {
            target_peer_id: target_peer_id.to_string(),
            payload,
        });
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

fn recount_open_peers(
    peers: &HashMap<String, PeerSlot>,
    open_peers: &Arc<Mutex<HashSet<String>>>,
    counter: &Arc<AtomicUsize>,
    using_relay: &Arc<AtomicBool>,
) {
    let mut open_set = HashSet::new();
    let mut any_relay = false;
    for (pid, slot) in peers {
        let is_open = slot
            .dc
            .as_ref()
            .map(|dc| dc.ready_state() == RTCDataChannelState::Open)
            .unwrap_or(false);
        if is_open {
            open_set.insert(pid.clone());
            any_relay |= slot.is_relay;
        }
    }
    counter.store(open_set.len(), Ordering::Relaxed);
    using_relay.store(any_relay, Ordering::Relaxed);
    *open_peers.lock().unwrap_or_else(|e| e.into_inner()) = open_set;
}

fn spawn_dc_writer(dc: Arc<RTCDataChannel>) -> mpsc::Sender<Bytes> {
    let (tx, mut rx) = mpsc::channel::<Bytes>(256);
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

fn encode_ping_frame(mono_epoch: Instant) -> Option<Bytes> {
    let sent_ms = mono_epoch.elapsed().as_millis() as u64;
    serde_json::to_vec(&DcFrame::Ping { sent_ms })
        .ok()
        .map(Bytes::from)
}

#[allow(clippy::too_many_arguments)]
fn attach_dc_handlers(
    peer_id: String,
    conn_gen: u64,
    dc: Arc<RTCDataChannel>,
    cmd_tx: UnboundedSender<MeshCmd>,
    incoming_envs: Arc<Mutex<VecDeque<EncryptedEnvelope>>>,
    peer_rtts: Arc<Mutex<HashMap<String, u32>>>,
    mono_epoch: Instant,
) {
    if dc.ready_state() == RTCDataChannelState::Open {
        info!(peer = %peer_id, "mod-party: P2P DataChannel комнаты уже открыт");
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
                    info!(peer = %pid, "mod-party: P2P DataChannel комнаты открыт");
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
    let tx_close = cmd_tx;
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
    let dc_reply_weak = Arc::downgrade(&dc);
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let pid = pid_msg.clone();
        let dc_weak = dc_reply_weak.clone();
        let envs = Arc::clone(&incoming_envs);
        let rtts = Arc::clone(&peer_rtts);
        Box::pin(async move {
            let Ok(frame) = serde_json::from_slice::<DcFrame>(msg.data.as_ref()) else {
                return;
            };
            match frame {
                DcFrame::Ping { sent_ms } => {
                    // Мгновенный Pong прямо на сетевом потоке — честные ~1 мс без UI-таймера
                    if let Some(dc) = dc_weak.upgrade() {
                        if let Ok(raw) = serde_json::to_vec(&DcFrame::Pong { sent_ms }) {
                            let _ = dc.send(&Bytes::from(raw)).await;
                        }
                    }
                }
                DcFrame::Pong { sent_ms } => {
                    let now = mono_epoch.elapsed().as_millis() as u64;
                    if let Some(rtt) = now.checked_sub(sent_ms) {
                        if rtt < MAX_VALID_RTT_MS {
                            rtts.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(pid, rtt as u32);
                        }
                    }
                }
                DcFrame::Env { env } => {
                    envs.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_back(env);
                }
            }
        })
    }));
}

#[allow(clippy::too_many_arguments)]
async fn create_party_pc(
    peer_id: &str,
    conn_gen: u64,
    ice_servers: &[IceServerConfig],
    cmd_tx: &UnboundedSender<MeshCmd>,
    out_signals: &Arc<Mutex<VecDeque<OutgoingPartySignal>>>,
    incoming_envs: &Arc<Mutex<VecDeque<EncryptedEnvelope>>>,
    peer_rtts: &Arc<Mutex<HashMap<String, u32>>>,
    mono_epoch: Instant,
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
                            channel: RtcChannel::Party,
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
    let envs_dc = Arc::clone(incoming_envs);
    let rtts_dc = Arc::clone(peer_rtts);
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let pid = pid_dc.clone();
        let tx = tx_dc.clone();
        let envs = Arc::clone(&envs_dc);
        let rtts = Arc::clone(&rtts_dc);
        Box::pin(async move {
            attach_dc_handlers(pid, conn_gen, dc, tx, envs, rtts, mono_epoch);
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
    out_signals: &Arc<Mutex<VecDeque<OutgoingPartySignal>>>,
    incoming_envs: &Arc<Mutex<VecDeque<EncryptedEnvelope>>>,
    peer_rtts: &Arc<Mutex<HashMap<String, u32>>>,
    mono_epoch: Instant,
) {
    let pc = match create_party_pc(
        peer_id,
        conn_gen,
        ice_servers,
        cmd_tx,
        out_signals,
        incoming_envs,
        peer_rtts,
        mono_epoch,
    )
    .await
    {
        Ok(pc) => pc,
        Err(err) => {
            warn!(peer = %peer_id, "mod-party: ошибка создания PartyMesh PC: {err}");
            return;
        }
    };

    let dc_init = RTCDataChannelInit {
        ordered: Some(true),
        ..Default::default()
    };
    let dc = match pc.create_data_channel("opvs-party", Some(dc_init)).await {
        Ok(dc) => dc,
        Err(err) => {
            warn!(peer = %peer_id, "mod-party: ошибка создания opvs-party DataChannel: {err}");
            let _ = pc.close().await;
            return;
        }
    };

    attach_dc_handlers(
        peer_id.to_string(),
        conn_gen,
        Arc::clone(&dc),
        cmd_tx.clone(),
        Arc::clone(incoming_envs),
        Arc::clone(peer_rtts),
        mono_epoch,
    );

    let offer = match pc.create_offer(None).await {
        Ok(o) => o,
        Err(err) => {
            warn!(peer = %peer_id, "mod-party: create_offer: {err}");
            let _ = pc.close().await;
            return;
        }
    };
    if let Err(err) = pc.set_local_description(offer.clone()).await {
        warn!(peer = %peer_id, "mod-party: set_local_description(offer): {err}");
        let _ = pc.close().await;
        return;
    }

    push_signal(
        out_signals,
        peer_id,
        RtcSignalPayload::Offer {
            channel: RtcChannel::Party,
            sdp: offer.sdp,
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
            warn!("mod-party: add_ice_candidate (queue): {err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_party_mesh_actor(
    local_peer_id: String,
    initial_peers: Vec<String>,
    mut ice_servers: Vec<IceServerConfig>,
    cmd_tx: UnboundedSender<MeshCmd>,
    mut cmd_rx: UnboundedReceiver<MeshCmd>,
    out_signals: Arc<Mutex<VecDeque<OutgoingPartySignal>>>,
    incoming_envs: Arc<Mutex<VecDeque<EncryptedEnvelope>>>,
    open_peers: Arc<Mutex<HashSet<String>>>,
    peer_rtts: Arc<Mutex<HashMap<String, u32>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
) {
    let mono_epoch = Instant::now();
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
                &out_signals,
                &incoming_envs,
                &peer_rtts,
                mono_epoch,
            )
            .await;
        }
    }

    let mut ping_interval = tokio::time::interval(Duration::from_millis(PING_INTERVAL_MS));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ping_interval.tick().await;

    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                if let Some(frame) = encode_ping_frame(mono_epoch) {
                    for slot in peers.values() {
                        if let Some(dc) = slot.dc.as_ref() {
                            if dc.ready_state() == RTCDataChannelState::Open {
                                let dc_cl = Arc::clone(dc);
                                let f_cl = frame.clone();
                                tokio::spawn(async move {
                                    let _ = dc_cl.send(&f_cl).await;
                                });
                            }
                        }
                    }
                }
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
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
                                                    peer_rtts
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .remove(&pid);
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
                                    &out_signals,
                                    &incoming_envs,
                                    &peer_rtts,
                                    mono_epoch,
                                )
                                .await;
                            }
                        }
                        recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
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
                            "mod-party: обновлён ICE/TURN пул — пересборка P2P-каналов комнаты"
                        );
                        let mut reconnect_ids: HashSet<String> = known_peers.clone();
                        reconnect_ids.extend(peers.keys().cloned());
                        for (_, slot) in peers.drain() {
                                                    let _ = slot.pc.close().await;
                                                }
                                                peer_rtts
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .clear();
                                                recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);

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
                                    &out_signals,
                                    &incoming_envs,
                                    &peer_rtts,
                                    mono_epoch,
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
                                if let Some(old) = peers.remove(&from) {
                                    let _ = old.pc.close().await;
                                }

                                let gen = next_conn_gen;
                                next_conn_gen = next_conn_gen.wrapping_add(1);
                                let pc = match create_party_pc(
                                    &from,
                                    gen,
                                    &ice_servers,
                                    &cmd_tx,
                                    &out_signals,
                                    &incoming_envs,
                                    &peer_rtts,
                                    mono_epoch,
                                )
                                .await
                                {
                                    Ok(pc) => pc,
                                    Err(err) => {
                                        warn!(peer = %from, "mod-party: ошибка PC на Offer: {err}");
                                        continue;
                                    }
                                };

                                let Ok(desc) = RTCSessionDescription::offer(sdp) else {
                                    let _ = pc.close().await;
                                    continue;
                                };
                                if pc.set_remote_description(desc).await.is_err() {
                                    let _ = pc.close().await;
                                    continue;
                                }
                                let Ok(answer) = pc.create_answer(None).await else {
                                    let _ = pc.close().await;
                                    continue;
                                };
                                if pc.set_local_description(answer.clone()).await.is_err() {
                                    let _ = pc.close().await;
                                    continue;
                                }

                                push_signal(
                                    &out_signals,
                                    &from,
                                    RtcSignalPayload::Answer {
                                        channel: RtcChannel::Party,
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
                                                                recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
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
                                                                        let _ = slot.pc.add_ice_candidate(init).await;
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
                                                                                                peer_rtts
                                                                                                    .lock()
                                                                                                    .unwrap_or_else(|e| e.into_inner())
                                                                                                    .remove(&from);
                                                                                                recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
                            }
                        }
                    }

                    MeshCmd::SendToPeer { peer_id, frame } => {
                                            if let Some(slot) = peers.get(&peer_id) {
                                                if let Some(tx) = slot.writer_tx.as_ref() {
                                                    if let Err(mpsc::error::TrySendError::Full(f)) = tx.try_send(frame) {
                                                        let _ = tokio::time::timeout(
                                                            Duration::from_millis(150),
                                                            tx.send(f),
                                                        )
                                                        .await;
                                                    }
                                                }
                                            }
                                        }

                                        MeshCmd::Broadcast { frame } => {
                                            for slot in peers.values() {
                                                if let Some(tx) = slot.writer_tx.as_ref() {
                                                    if let Err(mpsc::error::TrySendError::Full(f)) =
                                                        tx.try_send(frame.clone())
                                                    {
                                                        let _ = tokio::time::timeout(
                                                            Duration::from_millis(150),
                                                            tx.send(f),
                                                        )
                                                        .await;
                                                    }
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
                                let writer = spawn_dc_writer(Arc::clone(&dc));
                                slot.writer_tx = Some(writer);
                                slot.dc = Some(Arc::clone(&dc));
                                slot.ice_attempts = 0;
                                spawn_route_probe(
                                    peer_id.clone(),
                                    conn_gen,
                                    Arc::clone(&slot.pc),
                                    cmd_tx.clone(),
                                );
                                // Первый замер RTT сразу при открытии P2P-канала
                                if let Some(ping) = encode_ping_frame(mono_epoch) {
                                    tokio::spawn(async move {
                                        let _ = dc.send(&ping).await;
                                    });
                                }
                            }
                        }
                        recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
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
                                    "mod-party: определён маршрут P2P-канала комнаты"
                                );
                            }
                        }
                        recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
                    }

                    MeshCmd::PeerIceRetry { peer_id, conn_gen } => {
                        let prev_attempts = peers
                            .get(&peer_id)
                            .filter(|s| s.conn_gen == conn_gen)
                            .map(|s| s.ice_attempts);
                        let Some(prev) = prev_attempts else {
                            continue;
                        };
                        if prev >= MAX_ICE_RESTART_ATTEMPTS {
                                                    warn!(peer = %peer_id, "mod-party: исчерпаны попытки ICE-рестарта комнаты");
                                                    if let Some(slot) = peers.remove(&peer_id) {
                                                        let _ = slot.pc.close().await;
                                                    }
                                                    peer_rtts
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .remove(&peer_id);
                                                    recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
                                                    continue;
                                                }
                        if local_peer_id < peer_id {
                            let attempt = prev + 1;
                            warn!(peer = %peer_id, attempt, "mod-party: ICE-рестарт P2P-канала комнаты");
                            let gen = next_conn_gen;
                            next_conn_gen = next_conn_gen.wrapping_add(1);
                            initiate_offer(
                                &peer_id,
                                gen,
                                attempt,
                                &ice_servers,
                                &mut peers,
                                &cmd_tx,
                                &out_signals,
                                &incoming_envs,
                                &peer_rtts,
                                mono_epoch,
                            )
                            .await;
                            recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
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
                                                    peer_rtts
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .remove(&peer_id);
                                                    recount_open_peers(&peers, &open_peers, &connected_peers, &using_relay);
                                                }
                                            }

                                            MeshCmd::Shutdown => {
                                                for (pid, slot) in peers.drain() {
                                                    push_signal(
                                                        &out_signals,
                                                        &pid,
                                                        RtcSignalPayload::Hangup {
                                                            channel: RtcChannel::Party,
                                                        },
                                                    );
                                                    let _ = slot.pc.close().await;
                                                }
                                                peer_rtts
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .clear();
                                                open_peers
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .clear();
                        connected_peers.store(0, Ordering::Relaxed);
                        using_relay.store(false, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{SyncCommand, WatchShareKind};
    use crate::store::PartyStore;

    #[test]
    fn party_mesh_connects_measures_low_rtt_and_transfers_envelope() {
        let host_store = PartyStore::new();
        let guest_store = PartyStore::new();
        host_store.set_active(true);
        guest_store.set_active(true);

        let (invite, host_hello) = host_store.create_room("Хост").unwrap();
        let guest_hello = guest_store
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host_store.handle_incoming(&guest_hello).unwrap();
        guest_store.handle_incoming(&host_hello).unwrap();

        let host_id = host_store.snapshot().local_peer_id;
        let guest_id = guest_store.snapshot().local_peer_id;

        let mesh_host = PartyMesh::new();
        let mesh_guest = PartyMesh::new();
        mesh_host.set_ice_servers(Vec::new(), false);
        mesh_guest.set_ice_servers(Vec::new(), false);

        mesh_host
            .start(host_id.clone(), vec![guest_id.clone()])
            .unwrap();
        mesh_guest
            .start(guest_id.clone(), vec![host_id.clone()])
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut rtt_ready = false;

        while Instant::now() < deadline {
            for sig in mesh_host.drain_outgoing_signals() {
                mesh_guest.handle_signal(IncomingRtcSignal {
                    from_peer_id: host_id.clone(),
                    payload: sig.payload,
                });
            }
            for sig in mesh_guest.drain_outgoing_signals() {
                mesh_host.handle_signal(IncomingRtcSignal {
                    from_peer_id: guest_id.clone(),
                    payload: sig.payload,
                });
            }

            if mesh_host.connected_peers() == 1
                && mesh_guest.connected_peers() == 1
                && mesh_host.worst_rtt_ms().is_some()
            {
                rtt_ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        assert!(rtt_ready, "PartyMesh не успел соединиться и измерить RTT");
        let measured = mesh_host.worst_rtt_ms().unwrap();
        assert!(
            measured < 250,
            "Локальный P2P RTT слишком высокий: {measured} мс"
        );

        let (_offer, offer_env) = host_store
            .share_watch_session(
                WatchShareKind::SyncplayLocal,
                "Mesh Test".into(),
                String::new(),
                120.0,
                0.0,
                false,
                String::new(),
                false,
            )
            .unwrap();
        guest_store.handle_incoming(&offer_env).unwrap();
        let (_accepted, join_env) = guest_store.accept_watch_session(None).unwrap();
        host_store.handle_incoming(&join_env).unwrap();

        let sync_env = host_store
            .send_sync(SyncCommand::Play {
                position: 77.5,
                seq: 0,
            })
            .unwrap();
        assert!(mesh_host.send_broadcast(&sync_env, std::slice::from_ref(&guest_id)));

        let mut got_sync = false;
        let recv_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < recv_deadline {
            for env in mesh_guest.drain_incoming() {
                let out = guest_store.handle_incoming(&env).unwrap();
                if let Some(SyncCommand::Play { position, .. }) = out.sync_cmd {
                    assert!((position - 77.5).abs() < f64::EPSILON);
                    got_sync = true;
                    break;
                }
            }
            if got_sync {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        mesh_host.stop();
        mesh_guest.stop();

        assert!(got_sync, "E2EE-конверт Syncplay не дошёл по P2P PartyMesh");
    }
}
