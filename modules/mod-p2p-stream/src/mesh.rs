use std::collections::{HashMap, HashSet, VecDeque};
use std::future::pending;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use mod_party::{
    default_ice_servers, filter_webrtc_ice_servers, IncomingRtcSignal, RtcChannel, RtcSignalPayload,
};
use opvs_core::IceServerConfig;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant as TokioInstant;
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

use crate::encoder::{EncodeConfig, EncodeMode, StreamEncoder, VideoCodecPref};
use crate::packet::{PacketKind, RemoteAudioTrack, StreamControl, StreamPacket, FLAG_EOF};
use crate::sink::LoopbackSink;

/// Максимум прямых зрителей от хоста до перехода в гибридный P2P Relay-режим.
pub const DEFAULT_HOST_FANOUT: usize = 4;
const MAX_ICE_RESTART_ATTEMPTS: u8 = 4;
const MAX_EARLY_ICE_PER_PEER: usize = 64;
const DC_WRITER_QUEUE_CAP: usize = 48;
const HOST_SEEK_DEBOUNCE_MS: u64 = 140;
const HOST_SEEK_WARMUP_COMP_SEC: f64 = 0.28;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingStreamSignal {
    pub target_peer_id: String,
    pub payload: RtcSignalPayload,
}

#[derive(Debug, Clone)]
pub struct HostStreamParams {
    pub media_path: PathBuf,
    pub title: String,
    pub duration: f64,
    pub start_sec: f64,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub max_height: u32,
    pub codec_pref: VideoCodecPref,
    pub tracks: Vec<RemoteAudioTrack>,
    pub default_audio_track: Option<i64>,
    pub multi_audio: bool,
    pub realtime_pacing: bool,
}

/// События от `StreamMesh` для приложения (`opvs-app`).
#[derive(Debug, Clone)]
pub enum StreamEvent {
    HostStarted {
        codec_label: String,
    },
    GuestStreamReady {
        title: String,
        codec_label: String,
        duration: f64,
        start_sec: f64,
        video_url: String,
        audio_url: Option<String>,
        tracks: Vec<RemoteAudioTrack>,
        multi_audio: bool,
    },
    GuestStreamReset {
        start_sec: f64,
    },
    GuestPaused {
        paused: bool,
    },
    Stopped {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshRole {
    Idle,
    Host,
    Guest,
}

enum StreamCmd {
    SyncPeers(Vec<String>),
    UpdateIceServers {
        servers: Vec<IceServerConfig>,
        restart_active: bool,
    },
    IncomingSignal(IncomingRtcSignal),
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
    PeerControl(String, StreamControl),
    RequestAudioTrack(i64),
    HostSeek(f64),
    HostUpdateQuality {
        bitrate_kbps: u32,
        max_height: u32,
    },
    HostSetPaused(bool),
    BroadcastPacket {
        gen: u32,
        pkt: StreamPacket,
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
    wanted_audio_track: Option<i64>,
    meta_sent: bool,
    ice_attempts: u8,
    is_relay: bool,
}

struct ActiveAudioTrack {
    encoder: StreamEncoder,
}

struct MeshRuntime {
    cmd_tx: UnboundedSender<StreamCmd>,
    thread: Option<JoinHandle<()>>,
}

struct MeshInner {
    role: MeshRole,
    runtime: Option<MeshRuntime>,
    codec_label: String,
    guest_sink: Option<Arc<Mutex<LoopbackSink>>>,
    ice_servers: Vec<IceServerConfig>,
}

/// Управляет P2P WebRTC-раздачей и приёмом видео + мульти-озвучки поверх `RtcChannel::Stream`.
#[derive(Clone)]
pub struct StreamMesh {
    inner: Arc<Mutex<MeshInner>>,
    out_signals: Arc<Mutex<VecDeque<OutgoingStreamSignal>>>,
    events: Arc<Mutex<VecDeque<StreamEvent>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

impl Default for StreamMesh {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamMesh {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MeshInner {
                role: MeshRole::Idle,
                runtime: None,
                codec_label: String::new(),
                guest_sink: None,
                ice_servers: default_ice_servers(),
            })),
            out_signals: Arc::new(Mutex::new(VecDeque::new())),
            events: Arc::new(Mutex::new(VecDeque::new())),
            connected_peers: Arc::new(AtomicUsize::new(0)),
            using_relay: Arc::new(AtomicBool::new(false)),
            active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn role(&self) -> MeshRole {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).role
    }

    pub fn connected_peers(&self) -> usize {
        self.connected_peers.load(Ordering::Relaxed)
    }

    pub fn is_using_relay(&self) -> bool {
        self.using_relay.load(Ordering::Relaxed)
    }

    pub fn codec_label(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .codec_label
            .clone()
    }

    /// Обновляет STUN/TURN пул; у хоста при `restart_active` пересобирает P2P-каналы без остановки энкодера.
    pub fn set_ice_servers(&self, servers: Vec<IceServerConfig>, restart_active: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.ice_servers = servers.clone();
        if let Some(rt) = inner.runtime.as_ref() {
            let _ = rt.cmd_tx.send(StreamCmd::UpdateIceServers {
                servers,
                restart_active,
            });
        }
    }

    /// Запускает раздачу от хоста (NVENC HEVC 10-bit / H.264 + опциональная мульти-озвучка).
    pub fn start_host(
        &self,
        local_peer_id: String,
        initial_peers: Vec<String>,
        params: HostStreamParams,
    ) -> Result<String> {
        self.stop();

        let ice_servers = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ice_servers
            .clone();
        let primary_mode = if params.multi_audio {
            EncodeMode::VideoOnly
        } else {
            EncodeMode::Muxed {
                audio_track_id: params.default_audio_track,
            }
        };

        let enc_cfg = EncodeConfig {
            video_bitrate_kbps: params.video_bitrate_kbps,
            audio_bitrate_kbps: params.audio_bitrate_kbps,
            max_height: params.max_height,
            start_sec: params.start_sec,
            mode: primary_mode,
            codec_pref: params.codec_pref,
            realtime_pacing: params.realtime_pacing,
        };

        let (encoder, pkt_rx) = StreamEncoder::start(&params.media_path, enc_cfg)?;
        let codec_label = encoder.active_codec().label().to_string();

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<StreamCmd>();
        let stream_gen = Arc::new(AtomicU32::new(1));
        spawn_encoder_forwarder(pkt_rx, cmd_tx.clone(), 1);

        let out_signals = Arc::clone(&self.out_signals);
        let events = Arc::clone(&self.events);
        let connected_peers = Arc::clone(&self.connected_peers);
        let using_relay = Arc::clone(&self.using_relay);
        let actor_tx = cmd_tx.clone();
        let codec_cl = codec_label.clone();

        let handle = thread::Builder::new()
            .name("opvs-stream-host-rtc".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        warn!("mod-p2p-stream: не удалось создать Tokio runtime: {err}");
                        return;
                    }
                };

                rt.block_on(run_host_actor(
                    local_peer_id,
                    initial_peers,
                    ice_servers,
                    params,
                    codec_cl,
                    encoder,
                    stream_gen,
                    actor_tx,
                    cmd_rx,
                    out_signals,
                    events,
                    connected_peers,
                    using_relay,
                ));
            })
            .map_err(|e| anyhow!("Не удалось запустить поток Host StreamMesh: {e}"))?;

        self.active.store(true, Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.role = MeshRole::Host;
        inner.codec_label = codec_label.clone();
        inner.runtime = Some(MeshRuntime {
            cmd_tx,
            thread: Some(handle),
        });
        drop(inner);

        push_event(
            &self.events,
            StreamEvent::HostStarted {
                codec_label: codec_label.clone(),
            },
        );
        info!(codec = %codec_label, "mod-p2p-stream: Host StreamMesh запущен");
        Ok(codec_label)
    }

    /// Запускает приёмник гостя: поднимает `LoopbackSink` и ждёт WebRTC Offer на `RtcChannel::Stream`.
    pub fn start_guest(&self, local_peer_id: String) -> Result<(String, String)> {
        self.stop();

        let ice_servers = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ice_servers
            .clone();
        let sink = Arc::new(Mutex::new(LoopbackSink::start()?));
        let (video_url, audio_url) = {
            let s = sink.lock().unwrap_or_else(|e| e.into_inner());
            (s.video_url(), s.audio_url())
        };

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<StreamCmd>();
        let out_signals = Arc::clone(&self.out_signals);
        let events = Arc::clone(&self.events);
        let connected_peers = Arc::clone(&self.connected_peers);
        let using_relay = Arc::clone(&self.using_relay);
        let actor_tx = cmd_tx.clone();
        let sink_actor = Arc::clone(&sink);

        let handle = thread::Builder::new()
            .name("opvs-stream-guest-rtc".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        warn!("mod-p2p-stream: не удалось создать Tokio runtime (guest): {err}");
                        return;
                    }
                };

                rt.block_on(run_guest_actor(
                    local_peer_id,
                    ice_servers,
                    sink_actor,
                    actor_tx,
                    cmd_rx,
                    out_signals,
                    events,
                    connected_peers,
                    using_relay,
                ));
            })
            .map_err(|e| anyhow!("Не удалось запустить поток Guest StreamMesh: {e}"))?;

        self.active.store(true, Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.role = MeshRole::Guest;
        inner.codec_label.clear();
        inner.guest_sink = Some(sink);
        inner.runtime = Some(MeshRuntime {
            cmd_tx,
            thread: Some(handle),
        });
        info!(video = %video_url, "mod-p2p-stream: Guest StreamMesh запущен");
        Ok((video_url, audio_url))
    }

    pub fn sync_peers(&self, peer_ids: Vec<String>) {
        if let Some(rt) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .as_ref()
        {
            let _ = rt.cmd_tx.send(StreamCmd::SyncPeers(peer_ids));
        }
    }

    pub fn host_seek(&self, position_sec: f64) -> Result<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.role != MeshRole::Host {
            bail!("Только хост может перематывать раздачу");
        }
        if let Some(rt) = inner.runtime.as_ref() {
            let _ = rt.cmd_tx.send(StreamCmd::HostSeek(position_sec.max(0.0)));
        }
        Ok(())
    }

    pub fn host_update_quality(&self, bitrate_kbps: u32, max_height: u32) -> Result<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.role != MeshRole::Host {
            bail!("Только хост может менять качество раздачи");
        }
        if let Some(rt) = inner.runtime.as_ref() {
            let _ = rt.cmd_tx.send(StreamCmd::HostUpdateQuality {
                bitrate_kbps,
                max_height,
            });
        }
        Ok(())
    }

    pub fn host_set_paused(&self, paused: bool) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.role != MeshRole::Host {
            return;
        }
        if let Some(rt) = inner.runtime.as_ref() {
            let _ = rt.cmd_tx.send(StreamCmd::HostSetPaused(paused));
        }
    }

    pub fn request_audio_track(&self, track_id: i64) -> Result<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.role != MeshRole::Guest {
            bail!("Выбор удалённой озвучки доступен только в режиме гостя");
        }
        if let Some(rt) = inner.runtime.as_ref() {
            let _ = rt.cmd_tx.send(StreamCmd::RequestAudioTrack(track_id));
        }
        Ok(())
    }

    pub fn handle_signal(&self, sig: IncomingRtcSignal) {
        if !self.is_active() {
            return;
        }
        let is_stream = matches!(
            sig.payload,
            RtcSignalPayload::Offer {
                channel: RtcChannel::Stream,
                ..
            } | RtcSignalPayload::Answer {
                channel: RtcChannel::Stream,
                ..
            } | RtcSignalPayload::IceCandidate {
                channel: RtcChannel::Stream,
                ..
            } | RtcSignalPayload::Hangup {
                channel: RtcChannel::Stream,
            }
        );
        if !is_stream {
            return;
        }
        if let Some(rt) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime
            .as_ref()
        {
            let _ = rt.cmd_tx.send(StreamCmd::IncomingSignal(sig));
        }
    }

    pub fn drain_outgoing_signals(&self) -> Vec<OutgoingStreamSignal> {
        self.out_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn drain_events(&self) -> Vec<StreamEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn stop(&self) {
        self.active.store(false, Ordering::Relaxed);
        let (runtime, sink) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.role = MeshRole::Idle;
            inner.codec_label.clear();
            (inner.runtime.take(), inner.guest_sink.take())
        };
        if let Some(mut rt) = runtime {
            let _ = rt.cmd_tx.send(StreamCmd::Shutdown);
            if let Some(h) = rt.thread.take() {
                let _ = h.join();
            }
        }
        if let Some(sink) = sink {
            sink.lock().unwrap_or_else(|e| e.into_inner()).stop();
        }
        self.connected_peers.store(0, Ordering::Relaxed);
        self.using_relay.store(false, Ordering::Relaxed);
    }
}

fn spawn_encoder_forwarder(
    pkt_rx: std::sync::mpsc::Receiver<StreamPacket>,
    cmd_tx: UnboundedSender<StreamCmd>,
    gen: u32,
) {
    let _ = thread::Builder::new()
        .name("opvs-stream-fwd".into())
        .spawn(move || {
            while let Ok(pkt) = pkt_rx.recv() {
                if cmd_tx
                    .send(StreamCmd::BroadcastPacket { gen, pkt })
                    .is_err()
                {
                    break;
                }
            }
        });
}

fn push_signal(
    out_signals: &Arc<Mutex<VecDeque<OutgoingStreamSignal>>>,
    target_peer_id: &str,
    payload: RtcSignalPayload,
) {
    out_signals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(OutgoingStreamSignal {
            target_peer_id: target_peer_id.to_string(),
            payload,
        });
}

fn push_event(events: &Arc<Mutex<VecDeque<StreamEvent>>>, ev: StreamEvent) {
    events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(ev);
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
    cmd_tx: UnboundedSender<StreamCmd>,
) {
    tokio::spawn(async move {
        let is_relay = detect_is_relay(&pc).await;
        let _ = cmd_tx.send(StreamCmd::PeerRouteDetected {
            peer_id,
            conn_gen,
            is_relay,
        });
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

fn spawn_dc_writer(dc: Arc<RTCDataChannel>) -> mpsc::Sender<Bytes> {
    // Ограниченная очередь чанков на зрителя — строгий порядок отправки без накопления секундного лага
    let (tx, mut rx) = mpsc::channel::<Bytes>(DC_WRITER_QUEUE_CAP);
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

fn attach_stream_dc_handlers(
    peer_id: String,
    conn_gen: u64,
    dc: Arc<RTCDataChannel>,
    cmd_tx: UnboundedSender<StreamCmd>,
    guest_sink: Option<Arc<Mutex<LoopbackSink>>>,
) {
    if dc.ready_state() == RTCDataChannelState::Open {
        let _ = cmd_tx.send(StreamCmd::PeerChannelOpen {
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
                    info!(peer = %pid, "mod-p2p-stream: DataChannel стрима открыт");
                    let _ = tx.send(StreamCmd::PeerChannelOpen {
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
            let _ = tx.send(StreamCmd::PeerClosed {
                peer_id: pid,
                conn_gen,
            });
        })
    }));

    let pid_msg = peer_id;
    let tx_msg = cmd_tx;
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let pid = pid_msg.clone();
        let tx = tx_msg.clone();
        let sink = guest_sink.clone();
        Box::pin(async move {
            let Ok(pkt) = StreamPacket::decode(msg.data.as_ref()) else {
                return;
            };
            match pkt.kind {
                PacketKind::Control => {
                    if let Ok(ctrl) = StreamControl::from_packet(&pkt) {
                        // Сбрасываем LoopbackSink синхронно до прихода первых новых TS-пакетов,
                        // чтобы не потерять стартовый IDR-кадр и PAT/PMT при перемотке.
                        if matches!(
                            ctrl,
                            StreamControl::StreamMeta { .. }
                                | StreamControl::StreamReset { .. }
                                | StreamControl::StreamStopped
                        ) {
                            if let Some(sink) = sink {
                                sink.lock().unwrap_or_else(|e| e.into_inner()).reset();
                            }
                        }
                        let _ = tx.send(StreamCmd::PeerControl(pid, ctrl));
                    }
                }
                PacketKind::MuxedTs | PacketKind::VideoTs => {
                    if (pkt.flags & FLAG_EOF) == 0 && !pkt.payload.is_empty() {
                        if let Some(sink) = sink {
                            sink.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push_video(pkt.payload);
                        }
                    }
                }
                PacketKind::AudioTs => {
                    if (pkt.flags & FLAG_EOF) == 0 && !pkt.payload.is_empty() {
                        if let Some(sink) = sink {
                            sink.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push_audio(pkt.payload);
                        }
                    }
                }
            }
        })
    }));
}

async fn create_stream_pc(
    peer_id: &str,
    conn_gen: u64,
    ice_servers: &[IceServerConfig],
    cmd_tx: &UnboundedSender<StreamCmd>,
    out_signals: &Arc<Mutex<VecDeque<OutgoingStreamSignal>>>,
    guest_sink: Option<Arc<Mutex<LoopbackSink>>>,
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
                            channel: RtcChannel::Stream,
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
                    let _ = tx.send(StreamCmd::PeerConnected {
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
                            let _ = tx.send(StreamCmd::PeerIceRetry {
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
                    let _ = tx.send(StreamCmd::PeerConnected {
                        peer_id: pid,
                        conn_gen,
                    });
                }
                RTCPeerConnectionState::Closed => {
                    let _ = tx.send(StreamCmd::PeerClosed {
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
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let pid = pid_dc.clone();
        let tx = tx_dc.clone();
        let sink = guest_sink.clone();
        Box::pin(async move {
            attach_stream_dc_handlers(pid, conn_gen, dc, tx, sink);
        })
    }));

    Ok(pc)
}

async fn flush_pending_ice(slot: &mut PeerSlot) {
    let drained: Vec<_> = std::mem::take(&mut slot.pending_ice);
    for cand in drained {
        if let Err(err) = slot.pc.add_ice_candidate(cand).await {
            warn!("mod-p2p-stream: add_ice_candidate (queue): {err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn host_initiate_offer(
    peer_id: &str,
    conn_gen: u64,
    ice_attempts: u8,
    ice_servers: &[IceServerConfig],
    wanted_track: Option<i64>,
    peers: &mut HashMap<String, PeerSlot>,
    cmd_tx: &UnboundedSender<StreamCmd>,
    out_signals: &Arc<Mutex<VecDeque<OutgoingStreamSignal>>>,
) {
    let pc = match create_stream_pc(peer_id, conn_gen, ice_servers, cmd_tx, out_signals, None).await
    {
        Ok(pc) => pc,
        Err(err) => {
            warn!(peer = %peer_id, "mod-p2p-stream: ошибка создания PC: {err}");
            return;
        }
    };

    // Упорядоченный DataChannel: для HEVC/H.264 MPEG-TS критичен порядок и целостность P-кадров
    let dc_init = RTCDataChannelInit {
        ordered: Some(true),
        ..Default::default()
    };
    let dc = match pc.create_data_channel("opvs-stream", Some(dc_init)).await {
        Ok(dc) => dc,
        Err(err) => {
            warn!(peer = %peer_id, "mod-p2p-stream: ошибка create_data_channel: {err}");
            let _ = pc.close().await;
            return;
        }
    };

    attach_stream_dc_handlers(
        peer_id.to_string(),
        conn_gen,
        Arc::clone(&dc),
        cmd_tx.clone(),
        None,
    );

    let offer = match pc.create_offer(None).await {
        Ok(o) => o,
        Err(err) => {
            warn!(peer = %peer_id, "mod-p2p-stream: create_offer: {err}");
            let _ = pc.close().await;
            return;
        }
    };
    if let Err(err) = pc.set_local_description(offer.clone()).await {
        warn!(peer = %peer_id, "mod-p2p-stream: set_local_description: {err}");
        let _ = pc.close().await;
        return;
    }

    push_signal(
        out_signals,
        peer_id,
        RtcSignalPayload::Offer {
            channel: RtcChannel::Stream,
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
            wanted_audio_track: wanted_track,
            meta_sent: false,
            ice_attempts,
            is_relay: false,
        },
    ) {
        let _ = old.pc.close().await;
    }
}

async fn send_control_reliable(slot: &PeerSlot, ctrl: &StreamControl, seq: u32) {
    if let Some(tx) = slot.writer_tx.as_ref() {
        if let Ok(pkt) = ctrl.into_packet(seq) {
            let _ = tokio::time::timeout(Duration::from_millis(250), tx.send(pkt.encode())).await;
        }
    }
}

fn collect_wanted_audio_tracks(
    params: &HostStreamParams,
    peers: &HashMap<String, PeerSlot>,
) -> HashSet<i64> {
    let mut wanted: HashSet<i64> = peers
        .values()
        .filter(|slot| slot.writer_tx.is_some())
        .filter_map(|slot| slot.wanted_audio_track)
        .filter(|id| *id > 0)
        .collect();

    // Пре-старт дефолтной дорожки, чтобы при подключении гостя звук пошёл без задержки
    if wanted.is_empty() {
        if let Some(def) = params
            .default_audio_track
            .or_else(|| params.tracks.first().map(|t| t.id))
            .filter(|id| *id > 0)
        {
            wanted.insert(def);
        }
    }
    wanted
}

#[allow(clippy::too_many_arguments)]
async fn reconcile_audio_encoders(
    params: &HostStreamParams,
    current_start_sec: f64,
    gen: u32,
    is_paused: bool,
    peers: &HashMap<String, PeerSlot>,
    audio_encoders: &mut HashMap<i64, ActiveAudioTrack>,
    audio_startup_bufs: &mut HashMap<i64, VecDeque<Bytes>>,
    cmd_tx: &UnboundedSender<StreamCmd>,
) {
    if !params.multi_audio {
        return;
    }

    let wanted = collect_wanted_audio_tracks(params, peers);

    let stale: Vec<i64> = audio_encoders
        .keys()
        .filter(|id| !wanted.contains(id))
        .copied()
        .collect();
    let mut to_stop = Vec::new();
    for id in stale {
        if let Some(active) = audio_encoders.remove(&id) {
            audio_startup_bufs.remove(&id);
            to_stop.push((id, active));
        }
    }
    if !to_stop.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            for (id, mut active) in to_stop {
                active.encoder.stop();
                info!(
                    track_id = id,
                    "mod-p2p-stream: остановлена неиспользуемая аудиодорожка"
                );
            }
        })
        .await;
    }

    for track_id in wanted {
        if audio_encoders.contains_key(&track_id) {
            continue;
        }
        let cfg = EncodeConfig {
            audio_bitrate_kbps: params.audio_bitrate_kbps,
            start_sec: current_start_sec,
            mode: EncodeMode::AudioOnly {
                audio_track_id: track_id,
            },
            realtime_pacing: params.realtime_pacing,
            ..EncodeConfig::default()
        };
        let media_path = params.media_path.clone();
        match tokio::task::spawn_blocking(move || StreamEncoder::start(&media_path, cfg)).await {
            Ok(Ok((enc, rx))) => {
                enc.set_paused(is_paused);
                spawn_encoder_forwarder(rx, cmd_tx.clone(), gen);
                audio_encoders.insert(track_id, ActiveAudioTrack { encoder: enc });
                info!(track_id, "mod-p2p-stream: запущена on-demand аудиодорожка");
            }
            Ok(Err(err)) => {
                warn!(
                    track_id,
                    "mod-p2p-stream: не удалось запустить аудиодорожку: {err}"
                );
            }
            Err(err) => {
                warn!(
                    track_id,
                    "mod-p2p-stream: ошибка задачи запуска аудиодорожки: {err}"
                );
            }
        }
    }
}

fn calc_live_pos(base_sec: f64, started_at: Instant, is_paused: bool, duration: f64) -> f64 {
    let pos = if is_paused {
        base_sec
    } else {
        base_sec + started_at.elapsed().as_secs_f64()
    };
    if duration > 0.0 {
        pos.clamp(0.0, duration)
    } else {
        pos.max(0.0)
    }
}

fn compute_compensated_seek_pos(
    requested_pos: f64,
    elapsed_since_request: Duration,
    is_paused: bool,
    duration: f64,
) -> f64 {
    let raw = if is_paused {
        requested_pos
    } else {
        requested_pos + elapsed_since_request.as_secs_f64() + HOST_SEEK_WARMUP_COMP_SEC
    };
    if duration > 1.0 {
        raw.clamp(0.0, (duration - 0.5).max(0.0))
    } else {
        raw.max(0.0)
    }
}

async fn wait_optional_deadline(deadline: Option<TokioInstant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => pending::<()>().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_host_seek(
    requested_pos: f64,
    requested_at: Instant,
    params: &HostStreamParams,
    is_paused: bool,
    peers: &HashMap<String, PeerSlot>,
    primary_encoder: &mut Option<StreamEncoder>,
    audio_encoders: &mut HashMap<i64, ActiveAudioTrack>,
    startup_buf: &mut VecDeque<Bytes>,
    audio_startup_bufs: &mut HashMap<i64, VecDeque<Bytes>>,
    stream_gen: &Arc<AtomicU32>,
    current_start_sec: &mut f64,
    stream_wall_started: &mut Instant,
    ctrl_seq: &mut u32,
    cmd_tx: &UnboundedSender<StreamCmd>,
) {
    let target_pos = compute_compensated_seek_pos(
        requested_pos,
        requested_at.elapsed(),
        is_paused,
        params.duration,
    );
    info!(
        req_sec = requested_pos,
        target_sec = target_pos,
        paused = is_paused,
        "mod-p2p-stream: хост перематывает раздачу"
    );

    let next_gen = stream_gen.fetch_add(1, Ordering::SeqCst) + 1;
    *current_start_sec = target_pos;
    *stream_wall_started = Instant::now();
    startup_buf.clear();
    audio_startup_bufs.clear();

    // Параллельно гасим старые энкодеры в blocking-пуле, не блокируя Tokio-актор
    let old_audio: Vec<ActiveAudioTrack> = audio_encoders.drain().map(|(_, v)| v).collect();
    let old_primary = primary_encoder.take();
    let _ = tokio::task::spawn_blocking(move || {
        thread::scope(|s| {
            if let Some(mut primary) = old_primary {
                s.spawn(move || {
                    primary.stop();
                });
            }
            for mut active in old_audio {
                s.spawn(move || {
                    active.encoder.stop();
                });
            }
        });
    })
    .await;

    let primary_mode = if params.multi_audio {
        EncodeMode::VideoOnly
    } else {
        EncodeMode::Muxed {
            audio_track_id: params.default_audio_track,
        }
    };
    let primary_cfg = EncodeConfig {
        video_bitrate_kbps: params.video_bitrate_kbps,
        audio_bitrate_kbps: params.audio_bitrate_kbps,
        max_height: params.max_height,
        start_sec: target_pos,
        mode: primary_mode,
        codec_pref: params.codec_pref,
        realtime_pacing: params.realtime_pacing,
    };
    let wanted_audio: Vec<i64> = if params.multi_audio {
        collect_wanted_audio_tracks(params, peers)
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };

    let media_path = params.media_path.clone();
    let audio_bitrate_kbps = params.audio_bitrate_kbps;
    let realtime_pacing = params.realtime_pacing;
    // Параллельно поднимаем видео- и аудио-энкодеры в blocking-пуле с одной опорной точки времени
    let spawn_res = tokio::task::spawn_blocking(move || {
        thread::scope(|s| {
            let mp = &media_path;
            let primary_h = s.spawn(move || StreamEncoder::start(mp, primary_cfg));
            let mut audio_hs = Vec::with_capacity(wanted_audio.len());
            for track_id in wanted_audio {
                let acfg = EncodeConfig {
                    audio_bitrate_kbps,
                    start_sec: target_pos,
                    mode: EncodeMode::AudioOnly {
                        audio_track_id: track_id,
                    },
                    realtime_pacing,
                    ..EncodeConfig::default()
                };
                audio_hs.push((track_id, s.spawn(move || StreamEncoder::start(mp, acfg))));
            }

            let p_res = primary_h.join();
            let a_res: Vec<_> = audio_hs
                .into_iter()
                .map(|(tid, h)| (tid, h.join()))
                .collect();
            (p_res, a_res)
        })
    })
    .await;

    let Ok((primary_res, audio_results)) = spawn_res else {
        warn!("mod-p2p-stream: паника blocking-задачи перезапуска кодировщика");
        return;
    };

    match primary_res {
        Ok(Ok((enc, rx))) => {
            enc.set_paused(is_paused);
            *primary_encoder = Some(enc);
            *stream_wall_started = Instant::now();
            spawn_encoder_forwarder(rx, cmd_tx.clone(), next_gen);

            for (track_id, res) in audio_results {
                match res {
                    Ok(Ok((a_enc, a_rx))) => {
                        a_enc.set_paused(is_paused);
                        spawn_encoder_forwarder(a_rx, cmd_tx.clone(), next_gen);
                        audio_encoders.insert(track_id, ActiveAudioTrack { encoder: a_enc });
                        info!(
                            track_id,
                            "mod-p2p-stream: перезапущена on-demand аудиодорожка"
                        );
                    }
                    Ok(Err(err)) => {
                        warn!(
                            track_id,
                            "mod-p2p-stream: ошибка перезапуска аудиодорожки: {err}"
                        );
                    }
                    Err(_) => {
                        warn!(track_id, "mod-p2p-stream: паника потока аудиодорожки");
                    }
                }
            }

            *ctrl_seq = ctrl_seq.wrapping_add(1);
            let reset_ctrl = StreamControl::StreamReset {
                start_sec: target_pos,
            };
            for slot in peers.values() {
                send_control_reliable(slot, &reset_ctrl, *ctrl_seq).await;
            }
            if is_paused {
                *ctrl_seq = ctrl_seq.wrapping_add(1);
                let pause_ctrl = StreamControl::StreamPaused { paused: true };
                for slot in peers.values() {
                    send_control_reliable(slot, &pause_ctrl, *ctrl_seq).await;
                }
            }
        }
        Ok(Err(err)) => {
            warn!("mod-p2p-stream: ошибка перезапуска после seek: {err}");
        }
        Err(_) => {
            warn!("mod-p2p-stream: паника потока перезапуска кодировщика");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_host_actor(
    local_peer_id: String,
    initial_peers: Vec<String>,
    mut ice_servers: Vec<IceServerConfig>,
    mut params: HostStreamParams,
    codec_label: String,
    primary_encoder: StreamEncoder,
    stream_gen: Arc<AtomicU32>,
    cmd_tx: UnboundedSender<StreamCmd>,
    mut cmd_rx: UnboundedReceiver<StreamCmd>,
    out_signals: Arc<Mutex<VecDeque<OutgoingStreamSignal>>>,
    events: Arc<Mutex<VecDeque<StreamEvent>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
) {
    let mut primary_encoder = Some(primary_encoder);
    let mut peers: HashMap<String, PeerSlot> = HashMap::new();
    let mut audio_encoders: HashMap<i64, ActiveAudioTrack> = HashMap::new();
    let mut startup_buf: VecDeque<Bytes> = VecDeque::new();
    let mut audio_startup_bufs: HashMap<i64, VecDeque<Bytes>> = HashMap::new();
    let mut ctrl_seq: u32 = 0;
    let mut next_conn_gen: u64 = 1;
    let mut current_start_sec = params.start_sec;
    let mut stream_wall_started = Instant::now();
    let mut is_paused = false;
    let mut pending_seek: Option<(f64, Instant)> = None;
    let mut seek_deadline: Option<TokioInstant> = None;
    let default_track = params
        .default_audio_track
        .or_else(|| params.tracks.first().map(|t| t.id));

    // Сразу прогреваем дефолтную аудиодорожку, чтобы у гостя видео и звук пошли синхронно
    reconcile_audio_encoders(
        &params,
        current_start_sec,
        stream_gen.load(Ordering::Relaxed),
        is_paused,
        &peers,
        &mut audio_encoders,
        &mut audio_startup_bufs,
        &cmd_tx,
    )
    .await;

    for pid in initial_peers.into_iter().take(DEFAULT_HOST_FANOUT) {
        if pid != local_peer_id && !peers.contains_key(&pid) {
            let gen = next_conn_gen;
            next_conn_gen = next_conn_gen.wrapping_add(1);
            host_initiate_offer(
                &pid,
                gen,
                0,
                &ice_servers,
                default_track,
                &mut peers,
                &cmd_tx,
                &out_signals,
            )
            .await;
        }
    }

    loop {
        tokio::select! {
            biased;

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    StreamCmd::SyncPeers(active_list) => {
                        let wanted: HashSet<String> = active_list
                            .into_iter()
                            .filter(|id| id != &local_peer_id)
                            .collect();

                        let stale: Vec<String> = peers
                            .keys()
                            .filter(|id| !wanted.contains(*id))
                            .cloned()
                            .collect();
                        for pid in stale {
                            if let Some(slot) = peers.remove(&pid) {
                                let _ = slot.pc.close().await;
                            }
                        }

                        for pid in wanted {
                            if peers.len() >= DEFAULT_HOST_FANOUT {
                                break;
                            }
                            if !peers.contains_key(&pid) {
                                let gen = next_conn_gen;
                                next_conn_gen = next_conn_gen.wrapping_add(1);
                                host_initiate_offer(
                                    &pid,
                                    gen,
                                    0,
                                    &ice_servers,
                                    default_track,
                                    &mut peers,
                                    &cmd_tx,
                                    &out_signals,
                                )
                                .await;
                            }
                        }

                        let live_pos = calc_live_pos(
                            current_start_sec,
                            stream_wall_started,
                            is_paused,
                            params.duration,
                        );
                        reconcile_audio_encoders(
                                                    &params,
                                                    live_pos,
                                                    stream_gen.load(Ordering::Relaxed),
                                                    is_paused,
                                                    &peers,
                                                    &mut audio_encoders,
                                                    &mut audio_startup_bufs,
                                                    &cmd_tx,
                                                )
                                                .await;
                                                recount_open_peers(&peers, &connected_peers, &using_relay);
                                            }

                                            StreamCmd::UpdateIceServers {
                        servers,
                        restart_active,
                    } => {
                        ice_servers = servers;
                        if !restart_active || peers.is_empty() {
                            continue;
                        }
                        info!(
                            servers = ice_servers.len(),
                            viewers = peers.len(),
                            "mod-p2p-stream: обновлён ICE/TURN пул — пересборка P2P-каналов зрителей"
                        );
                        let reconnect: Vec<(String, Option<i64>)> = peers
                            .iter()
                            .map(|(pid, slot)| (pid.clone(), slot.wanted_audio_track))
                            .collect();
                        for (_, slot) in peers.drain() {
                            let _ = slot.pc.close().await;
                        }
                        recount_open_peers(&peers, &connected_peers, &using_relay);
                        for (pid, wanted_track) in reconnect {
                            let gen = next_conn_gen;
                            next_conn_gen = next_conn_gen.wrapping_add(1);
                            host_initiate_offer(
                                &pid,
                                gen,
                                0,
                                &ice_servers,
                                wanted_track,
                                &mut peers,
                                &cmd_tx,
                                &out_signals,
                            )
                            .await;
                        }
                    }

                    StreamCmd::IncomingSignal(sig) => {
                        let from = sig.from_peer_id;
                        match sig.payload {
                            RtcSignalPayload::Answer { sdp, .. } => {
                                if let Some(slot) = peers.get_mut(&from) {
                                    if !slot.remote_desc_set {
                                        if let Ok(desc) = RTCSessionDescription::answer(sdp) {
                                            if slot.pc.set_remote_description(desc).await.is_ok() {
                                                slot.remote_desc_set = true;
                                                flush_pending_ice(slot).await;
                                            }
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
                                if let Some(slot) = peers.get_mut(&from) {
                                    let init = RTCIceCandidateInit {
                                        candidate,
                                        sdp_mid,
                                        sdp_mline_index,
                                        ..Default::default()
                                    };
                                    if slot.remote_desc_set {
                                        let _ = slot.pc.add_ice_candidate(init).await;
                                    } else {
                                        slot.pending_ice.push(init);
                                    }
                                }
                            }
                            RtcSignalPayload::Hangup { .. } => {
                                if let Some(slot) = peers.remove(&from) {
                                    let _ = slot.pc.close().await;
                                }
                                let live_pos = calc_live_pos(
                                    current_start_sec,
                                    stream_wall_started,
                                    is_paused,
                                    params.duration,
                                );
                                reconcile_audio_encoders(
                                                                    &params,
                                                                    live_pos,
                                                                    stream_gen.load(Ordering::Relaxed),
                                                                    is_paused,
                                                                    &peers,
                                                                    &mut audio_encoders,
                                                                    &mut audio_startup_bufs,
                                                                    &cmd_tx,
                                                                )
                                                                .await;
                                                                recount_open_peers(&peers, &connected_peers, &using_relay);
                                                            }
                                                            RtcSignalPayload::Offer { .. } => {}
                        }
                    }

                    StreamCmd::PeerChannelOpen {
                        peer_id,
                        conn_gen,
                        dc,
                    } => {
                        let live_pos = calc_live_pos(
                            current_start_sec,
                            stream_wall_started,
                            is_paused,
                            params.duration,
                        );
                        if let Some(slot) = peers.get_mut(&peer_id) {
                            if slot.conn_gen != conn_gen {
                                continue;
                            }
                            let writer = spawn_dc_writer(Arc::clone(&dc));
                            slot.dc = Some(dc);
                            slot.writer_tx = Some(writer);
                            slot.ice_attempts = 0;
                            spawn_route_probe(
                                peer_id.clone(),
                                conn_gen,
                                Arc::clone(&slot.pc),
                                cmd_tx.clone(),
                            );
                            if !slot.meta_sent {
                                let meta_start = if startup_buf.is_empty() {
                                    live_pos
                                } else {
                                    current_start_sec
                                };
                                ctrl_seq = ctrl_seq.wrapping_add(1);
                                let meta = StreamControl::StreamMeta {
                                    title: params.title.clone(),
                                    codec_label: codec_label.clone(),
                                    duration: params.duration,
                                    start_sec: meta_start,
                                    multi_audio: params.multi_audio,
                                    tracks: params.tracks.clone(),
                                };
                                send_control_reliable(slot, &meta, ctrl_seq).await;
                                if is_paused {
                                    ctrl_seq = ctrl_seq.wrapping_add(1);
                                    let pause_ctrl = StreamControl::StreamPaused { paused: true };
                                    send_control_reliable(slot, &pause_ctrl, ctrl_seq).await;
                                }
                                slot.meta_sent = true;
                            }
                            if let Some(tx) = slot.writer_tx.as_ref() {
                                                            for raw in &startup_buf {
                                                                let _ = tx.try_send(raw.clone());
                                                            }
                                                            if let Some(tid) = slot.wanted_audio_track {
                                                                if let Some(abuf) = audio_startup_bufs.get(&tid) {
                                                                    for raw in abuf {
                                                                        let _ = tx.try_send(raw.clone());
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                    reconcile_audio_encoders(
                                                        &params,
                                                        live_pos,
                                                        stream_gen.load(Ordering::Relaxed),
                                                        is_paused,
                                                        &peers,
                                                        &mut audio_encoders,
                                                        &mut audio_startup_bufs,
                                                        &cmd_tx,
                                                    )
                                                    .await;
                                                    recount_open_peers(&peers, &connected_peers, &using_relay);
                    }

                    StreamCmd::PeerConnected { peer_id, conn_gen } => {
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

                    StreamCmd::PeerRouteDetected {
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
                                    "mod-p2p-stream (host): определён маршрут зрителя"
                                );
                            }
                        }
                        recount_open_peers(&peers, &connected_peers, &using_relay);
                    }

                    StreamCmd::PeerIceRetry { peer_id, conn_gen } => {
                        let retry_info = peers
                            .get(&peer_id)
                            .filter(|s| s.conn_gen == conn_gen)
                            .map(|s| (s.ice_attempts, s.wanted_audio_track));
                        let Some((prev_attempts, wanted_track)) = retry_info else {
                            continue;
                        };
                        if prev_attempts >= MAX_ICE_RESTART_ATTEMPTS {
                            warn!(peer = %peer_id, "mod-p2p-stream: исчерпаны попытки ICE-рестарта зрителя");
                            if let Some(slot) = peers.remove(&peer_id) {
                                let _ = slot.pc.close().await;
                            }
                            recount_open_peers(&peers, &connected_peers, &using_relay);
                            continue;
                        }
                        let attempt = prev_attempts + 1;
                        warn!(
                            peer = %peer_id,
                            attempt,
                            "mod-p2p-stream: ICE-рестарт P2P-канала зрителя"
                        );
                        let gen = next_conn_gen;
                        next_conn_gen = next_conn_gen.wrapping_add(1);
                        host_initiate_offer(
                            &peer_id,
                            gen,
                            attempt,
                            &ice_servers,
                            wanted_track,
                            &mut peers,
                            &cmd_tx,
                            &out_signals,
                        )
                        .await;
                        recount_open_peers(&peers, &connected_peers, &using_relay);
                    }

                    StreamCmd::PeerClosed { peer_id, conn_gen } => {
                        let matches = peers
                            .get(&peer_id)
                            .map(|s| s.conn_gen == conn_gen)
                            .unwrap_or(false);
                        if matches {
                            if let Some(slot) = peers.remove(&peer_id) {
                                let _ = slot.pc.close().await;
                            }
                            let live_pos = calc_live_pos(
                                current_start_sec,
                                stream_wall_started,
                                is_paused,
                                params.duration,
                            );
                            reconcile_audio_encoders(
                                                            &params,
                                                            live_pos,
                                                            stream_gen.load(Ordering::Relaxed),
                                                            is_paused,
                                                            &peers,
                                                            &mut audio_encoders,
                                                            &mut audio_startup_bufs,
                                                            &cmd_tx,
                                                        )
                                                        .await;
                                                        recount_open_peers(&peers, &connected_peers, &using_relay);
                                                    }
                                                }

                                                StreamCmd::PeerControl(pid, ctrl) => {
                                                    if let StreamControl::SelectAudioTrack { track_id } = ctrl {
                                                        if let Some(slot) = peers.get_mut(&pid) {
                                                            slot.wanted_audio_track = Some(track_id);
                                                            info!(peer = %pid, track_id, "mod-p2p-stream: гость сменил дорожку озвучки");
                                                        }
                                                        let live_pos = calc_live_pos(
                                                            current_start_sec,
                                                            stream_wall_started,
                                                            is_paused,
                                                            params.duration,
                                                        );
                                                        reconcile_audio_encoders(
                                                            &params,
                                                            live_pos,
                                                            stream_gen.load(Ordering::Relaxed),
                                                            is_paused,
                                                            &peers,
                                                            &mut audio_encoders,
                                                            &mut audio_startup_bufs,
                                                            &cmd_tx,
                                                        )
                                                        .await;
                                                    }
                                                }

                    StreamCmd::HostSetPaused(paused) => {
                        if paused != is_paused {
                            if paused {
                                current_start_sec = calc_live_pos(
                                    current_start_sec,
                                    stream_wall_started,
                                    false,
                                    params.duration,
                                );
                            } else {
                                stream_wall_started = Instant::now();
                            }
                            is_paused = paused;
                        }
                        if let Some(enc) = primary_encoder.as_ref() {
                                                    enc.set_paused(paused);
                                                }
                                                for a in audio_encoders.values() {
                            a.encoder.set_paused(paused);
                        }
                        ctrl_seq = ctrl_seq.wrapping_add(1);
                        let ctrl = StreamControl::StreamPaused { paused };
                        for slot in peers.values() {
                            send_control_reliable(slot, &ctrl, ctrl_seq).await;
                        }
                    }

                    StreamCmd::HostSeek(pos) => {
                        // Сразу отсекаем пакеты старого поколения и схлопываем частые перемотки
                        if pending_seek.is_none() {
                            stream_gen.fetch_add(1, Ordering::SeqCst);
                            startup_buf.clear();
                            audio_startup_bufs.clear();
                        }
                        pending_seek = Some((pos, Instant::now()));
                        seek_deadline = Some(
                            TokioInstant::now() + Duration::from_millis(HOST_SEEK_DEBOUNCE_MS),
                        );
                    }

                    StreamCmd::HostUpdateQuality {
                        bitrate_kbps,
                        max_height,
                    } => {
                        if params.video_bitrate_kbps == bitrate_kbps
                            && params.max_height == max_height
                        {
                            continue;
                        }
                        params.video_bitrate_kbps = bitrate_kbps;
                        params.max_height = max_height;
                        let live_pos = calc_live_pos(
                            current_start_sec,
                            stream_wall_started,
                            is_paused,
                            params.duration,
                        );
                        if pending_seek.is_none() {
                            stream_gen.fetch_add(1, Ordering::SeqCst);
                            startup_buf.clear();
                            audio_startup_bufs.clear();
                        }
                        pending_seek = Some((live_pos, Instant::now()));
                        seek_deadline = Some(TokioInstant::now() + Duration::from_millis(60));
                        info!(
                            bitrate_kbps,
                            max_height,
                            live_pos,
                            "mod-p2p-stream: хост меняет качество раздачи на лету"
                        );
                    }

                    StreamCmd::BroadcastPacket { gen, pkt } => {
                        if gen != stream_gen.load(Ordering::Relaxed) {
                            continue;
                        }
                        if (pkt.flags & FLAG_EOF) != 0 || pkt.payload.is_empty() {
                            continue;
                        }
                        let encoded = pkt.encode();
                        match pkt.kind {
                            PacketKind::VideoTs | PacketKind::MuxedTs => {
                                let mut sent_any = false;
                                for slot in peers.values() {
                                    if let Some(tx) = slot.writer_tx.as_ref() {
                                        let _ = tx.try_send(encoded.clone());
                                        sent_any = true;
                                    }
                                }
                                if !sent_any {
                                    if startup_buf.len() >= 32 {
                                        startup_buf.pop_front();
                                    }
                                    startup_buf.push_back(encoded);
                                }
                            }
                            PacketKind::AudioTs => {
                                let target_track = pkt.track_id as i64;
                                let mut sent_any = false;
                                for slot in peers.values() {
                                    if slot.wanted_audio_track == Some(target_track) {
                                        if let Some(tx) = slot.writer_tx.as_ref() {
                                            let _ = tx.try_send(encoded.clone());
                                            sent_any = true;
                                        }
                                    }
                                }
                                if !sent_any {
                                    let buf = audio_startup_bufs.entry(target_track).or_default();
                                    if buf.len() >= 16 {
                                        buf.pop_front();
                                    }
                                    buf.push_back(encoded);
                                }
                            }
                            PacketKind::Control => {}
                        }
                    }

                    StreamCmd::RequestAudioTrack(_) => {}

                    StreamCmd::Shutdown => {
                        ctrl_seq = ctrl_seq.wrapping_add(1);
                        let stop_ctrl = StreamControl::StreamStopped;
                        for (pid, slot) in peers.drain() {
                            send_control_reliable(&slot, &stop_ctrl, ctrl_seq).await;
                            push_signal(
                                &out_signals,
                                &pid,
                                RtcSignalPayload::Hangup {
                                    channel: RtcChannel::Stream,
                                },
                            );
                            let _ = slot.pc.close().await;
                        }
                        let old_primary = primary_encoder.take();
                                                let old_audio: Vec<ActiveAudioTrack> =
                                                    audio_encoders.drain().map(|(_, a)| a).collect();
                                                let _ = tokio::task::spawn_blocking(move || {
                                                    if let Some(mut enc) = old_primary {
                                                        enc.stop();
                                                    }
                                                    for mut a in old_audio {
                                                        a.encoder.stop();
                                                    }
                                                })
                                                .await;
                        connected_peers.store(0, Ordering::Relaxed);
                        using_relay.store(false, Ordering::Relaxed);
                        push_event(
                            &events,
                            StreamEvent::Stopped {
                                reason: "Раздача остановлена".into(),
                            },
                        );
                        break;
                    }
                }
            }

            _ = wait_optional_deadline(seek_deadline) => {
                seek_deadline = None;
                if let Some((req_pos, req_at)) = pending_seek.take() {
                    execute_host_seek(
                        req_pos,
                        req_at,
                        &params,
                        is_paused,
                        &peers,
                        &mut primary_encoder,
                        &mut audio_encoders,
                        &mut startup_buf,
                        &mut audio_startup_bufs,
                        &stream_gen,
                        &mut current_start_sec,
                        &mut stream_wall_started,
                        &mut ctrl_seq,
                        &cmd_tx,
                    )
                    .await;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_guest_actor(
    local_peer_id: String,
    mut ice_servers: Vec<IceServerConfig>,
    sink: Arc<Mutex<LoopbackSink>>,
    cmd_tx: UnboundedSender<StreamCmd>,
    mut cmd_rx: UnboundedReceiver<StreamCmd>,
    out_signals: Arc<Mutex<VecDeque<OutgoingStreamSignal>>>,
    events: Arc<Mutex<VecDeque<StreamEvent>>>,
    connected_peers: Arc<AtomicUsize>,
    using_relay: Arc<AtomicBool>,
) {
    let mut peers: HashMap<String, PeerSlot> = HashMap::new();
    let mut early_ice: HashMap<String, Vec<RTCIceCandidateInit>> = HashMap::new();
    let mut ctrl_seq: u32 = 0;
    let mut next_conn_gen: u64 = 1;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            StreamCmd::UpdateIceServers { servers, .. } => {
                ice_servers = servers;
            }

            StreamCmd::IncomingSignal(sig) => {
                let from = sig.from_peer_id;
                if from == local_peer_id {
                    continue;
                }
                match sig.payload {
                    RtcSignalPayload::Offer { sdp, .. } => {
                        for (_, old) in peers.drain() {
                            let _ = old.pc.close().await;
                        }
                        sink.lock().unwrap_or_else(|e| e.into_inner()).reset();

                        let gen = next_conn_gen;
                        next_conn_gen = next_conn_gen.wrapping_add(1);
                        let pc = match create_stream_pc(
                            &from,
                            gen,
                            &ice_servers,
                            &cmd_tx,
                            &out_signals,
                            Some(Arc::clone(&sink)),
                        )
                        .await
                        {
                            Ok(pc) => pc,
                            Err(err) => {
                                warn!(peer = %from, "mod-p2p-stream (guest): ошибка PC: {err}");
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
                                channel: RtcChannel::Stream,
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
                                wanted_audio_track: None,
                                meta_sent: false,
                                ice_attempts: 0,
                                is_relay: false,
                            },
                        );
                        recount_open_peers(&peers, &connected_peers, &using_relay);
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
                        early_ice.remove(&from);
                        if let Some(slot) = peers.remove(&from) {
                            let _ = slot.pc.close().await;
                        }
                        sink.lock().unwrap_or_else(|e| e.into_inner()).reset();
                        recount_open_peers(&peers, &connected_peers, &using_relay);
                        push_event(
                            &events,
                            StreamEvent::Stopped {
                                reason: "Хост завершил стрим".into(),
                            },
                        );
                    }
                    RtcSignalPayload::Answer { .. } => {}
                }
            }

            StreamCmd::PeerChannelOpen {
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

            StreamCmd::PeerConnected { peer_id, conn_gen } => {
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

            StreamCmd::PeerRouteDetected {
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
                            "mod-p2p-stream (guest): определён маршрут приёма"
                        );
                    }
                }
                recount_open_peers(&peers, &connected_peers, &using_relay);
            }

            StreamCmd::PeerIceRetry { .. } => {
                // Гость пассивно ждёт переподключения Offer от хоста
            }

            StreamCmd::PeerClosed { peer_id, conn_gen } => {
                let matches = peers
                    .get(&peer_id)
                    .map(|s| s.conn_gen == conn_gen)
                    .unwrap_or(false);
                if matches {
                    if let Some(slot) = peers.remove(&peer_id) {
                        let _ = slot.pc.close().await;
                    }
                    sink.lock().unwrap_or_else(|e| e.into_inner()).reset();
                    recount_open_peers(&peers, &connected_peers, &using_relay);
                    push_event(
                        &events,
                        StreamEvent::Stopped {
                            reason: "Соединение со стримом разорвано".into(),
                        },
                    );
                }
            }

            StreamCmd::PeerControl(_, ctrl) => match ctrl {
                StreamControl::StreamMeta {
                    title,
                    codec_label,
                    duration,
                    start_sec,
                    multi_audio,
                    tracks,
                } => {
                    let (v_url, a_url) = {
                        let s = sink.lock().unwrap_or_else(|e| e.into_inner());
                        (s.video_url(), s.audio_url())
                    };
                    push_event(
                        &events,
                        StreamEvent::GuestStreamReady {
                            title,
                            codec_label,
                            duration,
                            start_sec,
                            video_url: v_url,
                            audio_url: if multi_audio { Some(a_url) } else { None },
                            tracks,
                            multi_audio,
                        },
                    );
                }
                StreamControl::StreamReset { start_sec } => {
                    // LoopbackSink уже сброшен синхронно в dc.on_message до прихода новых пакетов
                    push_event(&events, StreamEvent::GuestStreamReset { start_sec });
                }
                StreamControl::StreamPaused { paused } => {
                    push_event(&events, StreamEvent::GuestPaused { paused });
                }
                StreamControl::StreamStopped => {
                    push_event(
                        &events,
                        StreamEvent::Stopped {
                            reason: "Хост остановил стрим".into(),
                        },
                    );
                }
                StreamControl::SelectAudioTrack { .. } | StreamControl::RelayAssign { .. } => {}
            },

            StreamCmd::RequestAudioTrack(track_id) => {
                sink.lock().unwrap_or_else(|e| e.into_inner()).reset_audio();
                ctrl_seq = ctrl_seq.wrapping_add(1);
                let req = StreamControl::SelectAudioTrack { track_id };
                for slot in peers.values() {
                    send_control_reliable(slot, &req, ctrl_seq).await;
                }
            }

            StreamCmd::SyncPeers(_)
            | StreamCmd::HostSeek(_)
            | StreamCmd::HostUpdateQuality { .. }
            | StreamCmd::HostSetPaused(_)
            | StreamCmd::BroadcastPacket { .. } => {}

            StreamCmd::Shutdown => {
                for (pid, slot) in peers.drain() {
                    push_signal(
                        &out_signals,
                        &pid,
                        RtcSignalPayload::Hangup {
                            channel: RtcChannel::Stream,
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
    use crate::packet::TS_SYNC_BYTE;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    fn write_test_y4m(path: &std::path::Path, frames: usize) -> Result<()> {
        let (w, h) = (640usize, 360usize);
        let mut f = File::create(path)?;
        writeln!(f, "YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg")?;
        let y_len = w * h;
        let uv_len = (w / 2) * (h / 2);
        let mut y = vec![0u8; y_len];
        let uv = vec![128u8; uv_len];
        for i in 0..frames {
            writeln!(f, "FRAME")?;
            y.fill(50u8.wrapping_add((i * 5) as u8));
            f.write_all(&y)?;
            f.write_all(&uv)?;
            f.write_all(&uv)?;
        }
        f.flush()?;
        Ok(())
    }

    #[test]
    fn compensated_seek_pos_respects_pause_and_duration() {
        let paused_pos =
            compute_compensated_seek_pos(120.0, Duration::from_millis(140), true, 600.0);
        assert!((paused_pos - 120.0).abs() < 1e-6);

        let playing_pos =
            compute_compensated_seek_pos(120.0, Duration::from_millis(140), false, 600.0);
        assert!((playing_pos - (120.0 + 0.14 + HOST_SEEK_WARMUP_COMP_SEC)).abs() < 1e-3);

        let clamped = compute_compensated_seek_pos(599.8, Duration::from_millis(200), false, 600.0);
        assert!((clamped - 599.5).abs() < 1e-6);
    }

    #[test]
    fn webrtc_stream_mesh_transfers_nvenc_mpegts_to_guest_loopback() {
        let temp_y4m = std::env::temp_dir().join("opvs_mesh_step3b_test.y4m");
        write_test_y4m(&temp_y4m, 30).unwrap();

        let host = StreamMesh::new();
        let guest = StreamMesh::new();
        host.set_ice_servers(Vec::new(), false);
        guest.set_ice_servers(Vec::new(), false);

        let (guest_video_url, _) = guest.start_guest("guest-1".into()).unwrap();

        let params = HostStreamParams {
            media_path: temp_y4m.clone(),
            title: "Test NVENC Stream".into(),
            duration: 1.0,
            start_sec: 0.0,
            video_bitrate_kbps: 2500,
            audio_bitrate_kbps: 128,
            max_height: 360,
            codec_pref: VideoCodecPref::AutoHevc10Bit,
            tracks: Vec::new(),
            default_audio_track: None,
            multi_audio: true, // VideoOnly без аудиодорожек в .y4m
            realtime_pacing: true,
        };
        let codec = host
            .start_host("host-1".into(), vec!["guest-1".into()], params)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got_meta = false;

        while Instant::now() < deadline {
            for sig in host.drain_outgoing_signals() {
                guest.handle_signal(IncomingRtcSignal {
                    from_peer_id: "host-1".into(),
                    payload: sig.payload,
                });
            }
            for sig in guest.drain_outgoing_signals() {
                host.handle_signal(IncomingRtcSignal {
                    from_peer_id: "guest-1".into(),
                    payload: sig.payload,
                });
            }

            for ev in guest.drain_events() {
                if let StreamEvent::GuestStreamReady {
                    title,
                    duration,
                    start_sec,
                    ..
                } = ev
                {
                    assert_eq!(title, "Test NVENC Stream");
                    assert!((duration - 1.0).abs() < 0.01);
                    assert!(start_sec >= 0.0);
                    got_meta = true;
                }
            }

            if host.connected_peers() == 1 && guest.connected_peers() == 1 && got_meta {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        assert!(got_meta, "Гость не получил StreamMeta по WebRTC");

        let addr = guest_video_url
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        let mut client = TcpStream::connect(&addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client
            .write_all(b"GET /video.ts HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();

        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        let read_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < read_deadline {
            if let Ok(n) = client.read(&mut buf) {
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
                if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    if received.len() >= pos + 4 + 188 {
                        break;
                    }
                }
            }
        }

        host.stop();
        guest.stop();
        let _ = std::fs::remove_file(&temp_y4m);

        let hdr_end = received
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("LoopbackSink не вернул HTTP-заголовок");
        let body = &received[hdr_end + 4..];
        assert!(body.len() >= 188, "Тело MPEG-TS слишком короткое");
        assert_eq!(body[0], TS_SYNC_BYTE, "Первый байт потока должен быть 0x47");

        println!(
            "Step 3b P2P Stream OK: codec={}, received_ts_bytes={}",
            codec,
            body.len()
        );
    }

    #[test]
    fn rapid_host_seeks_coalesce_into_single_reset() {
        let temp_y4m = std::env::temp_dir().join("opvs_mesh_seek_coalesce_test.y4m");
        write_test_y4m(&temp_y4m, 60).unwrap();

        let host = StreamMesh::new();
        let guest = StreamMesh::new();
        host.set_ice_servers(Vec::new(), false);
        guest.set_ice_servers(Vec::new(), false);

        let _ = guest.start_guest("guest-2".into()).unwrap();
        let params = HostStreamParams {
            media_path: temp_y4m.clone(),
            title: "Seek Coalesce Test".into(),
            duration: 2.0,
            start_sec: 0.0,
            video_bitrate_kbps: 2500,
            audio_bitrate_kbps: 128,
            max_height: 360,
            codec_pref: VideoCodecPref::AutoHevc10Bit,
            tracks: Vec::new(),
            default_audio_track: None,
            multi_audio: true,
            realtime_pacing: true,
        };
        let _ = host
            .start_host("host-2".into(), vec!["guest-2".into()], params)
            .unwrap();

        let connect_deadline = Instant::now() + Duration::from_secs(10);
        let mut ready = false;
        while Instant::now() < connect_deadline {
            for sig in host.drain_outgoing_signals() {
                guest.handle_signal(IncomingRtcSignal {
                    from_peer_id: "host-2".into(),
                    payload: sig.payload,
                });
            }
            for sig in guest.drain_outgoing_signals() {
                host.handle_signal(IncomingRtcSignal {
                    from_peer_id: "guest-2".into(),
                    payload: sig.payload,
                });
            }
            for ev in guest.drain_events() {
                if matches!(ev, StreamEvent::GuestStreamReady { .. }) {
                    ready = true;
                }
            }
            if ready {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ready, "Гость не подключился к хосту");

        // Пауза + три быстрые перемотки подряд должны схлопнуться в один StreamReset(0.35)
        host.host_set_paused(true);
        host.host_seek(0.10).unwrap();
        host.host_seek(0.20).unwrap();
        host.host_seek(0.35).unwrap();

        let mut resets = Vec::new();
        let mut quiet_until: Option<Instant> = None;
        let seek_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < seek_deadline {
            for ev in guest.drain_events() {
                if let StreamEvent::GuestStreamReset { start_sec } = ev {
                    resets.push(start_sec);
                    quiet_until = Some(Instant::now() + Duration::from_millis(350));
                }
            }
            if let Some(until) = quiet_until {
                if Instant::now() >= until {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        host.stop();
        guest.stop();
        let _ = std::fs::remove_file(&temp_y4m);

        assert_eq!(
            resets.len(),
            1,
            "Частые перемотки должны схлопнуться в 1 рестарт, получено: {:?}",
            resets
        );
        assert!(
            (resets[0] - 0.35).abs() < 0.01,
            "Ожидался start_sec=0.35, получено {}",
            resets[0]
        );
    }
}
