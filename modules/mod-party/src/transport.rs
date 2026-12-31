use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use rand_core::{OsRng, RngCore};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

use crate::protocol::EncryptedEnvelope;

pub const DEFAULT_BROKERS: &[&str] = &[
    "wss://broker.emqx.io:8084/mqtt",
    "wss://broker.hivemq.com:8884/mqtt",
];

const MAX_SEEN_NONCES: usize = 512;
const MAX_MQTT_PACKET_LEN: usize = 256 * 1024;

pub type HelloProvider = Arc<dyn Fn() -> Option<EncryptedEnvelope> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportStatus {
    pub active: bool,
    pub connected_brokers: usize,
    pub total_brokers: usize,
    pub topic: String,
}

struct SeenNonces {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenNonces {
    fn new() -> Self {
        Self {
            order: VecDeque::with_capacity(MAX_SEEN_NONCES),
            set: HashSet::with_capacity(MAX_SEEN_NONCES),
        }
    }

    /// Возвращает true, если конверт ещё не встречался (дедупликация Dual-Active).
    fn insert_if_new(&mut self, key: String) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        if self.order.len() >= MAX_SEEN_NONCES {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        self.order.push_back(key);
        true
    }
}

struct ActiveTransport {
    topic: String,
    total_brokers: usize,
    connected_brokers: Arc<AtomicUsize>,
    outgoing_tx: broadcast::Sender<Vec<u8>>,
    incoming_rx: Receiver<EncryptedEnvelope>,
    shutdown_tx: watch::Sender<bool>,
    runtime: Option<Runtime>,
}

impl ActiveTransport {
    fn shutdown(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(450));
        }
    }
}

impl Drop for ActiveTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Управляет фоновым Dual-Active WSS транспортом для активной комнаты.
#[derive(Clone, Default)]
pub struct PartyTransport {
    inner: Arc<Mutex<Option<ActiveTransport>>>,
}

impl PartyTransport {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
        }
    }

    pub fn connect(&self, room_id: &str, hello: EncryptedEnvelope) -> Result<()> {
        let fallback = Arc::new(hello);
        self.connect_with_hello_provider(room_id, Arc::new(move || Some((*fallback).clone())))
    }

    pub fn connect_with_hello_provider(
        &self,
        room_id: &str,
        hello_provider: HelloProvider,
    ) -> Result<()> {
        self.disconnect();

        let topic = format!("opvs/v1/room/{}", room_id.trim().to_uppercase());
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("opvs-party-wss")
            .enable_all()
            .build()
            .map_err(|e| anyhow!("Не удалось запустить Tokio runtime для mod-party: {e}"))?;

        let (outgoing_tx, _) = broadcast::channel::<Vec<u8>>(128);
        let (incoming_tx, incoming_rx) = mpsc::channel::<EncryptedEnvelope>();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let connected_brokers = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(SeenNonces::new()));

        for (idx, &broker_url) in DEFAULT_BROKERS.iter().enumerate() {
            let url = broker_url.to_string();
            let topic_cl = topic.clone();
            let hello_fn = Arc::clone(&hello_provider);
            let out_rx = outgoing_tx.subscribe();
            let in_tx = incoming_tx.clone();
            let stop_rx = shutdown_rx.clone();
            let conn_cnt = Arc::clone(&connected_brokers);
            let seen_cl = Arc::clone(&seen);

            runtime.spawn(async move {
                broker_loop(
                    idx, url, topic_cl, hello_fn, out_rx, in_tx, stop_rx, conn_cnt, seen_cl,
                )
                .await;
            });
        }

        info!(topic = %topic, brokers = DEFAULT_BROKERS.len(), "mod-party: запущен Dual-Active WSS");
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveTransport {
            topic,
            total_brokers: DEFAULT_BROKERS.len(),
            connected_brokers,
            outgoing_tx,
            incoming_rx,
            shutdown_tx,
            runtime: Some(runtime),
        });
        Ok(())
    }

    pub fn disconnect(&self) {
        if let Some(mut active) = self.inner.lock().unwrap().take() {
            let topic = active.topic.clone();
            active.shutdown();
            info!(topic = %topic, "mod-party: WSS транспорт остановлен");
        }
    }

    pub fn publish(&self, env: &EncryptedEnvelope) -> Result<()> {
        let guard = self.inner.lock().unwrap();
        let Some(active) = guard.as_ref() else {
            bail!("WSS транспорт не подключён");
        };
        let payload = serde_json::to_vec(env)?;
        let _ = active.outgoing_tx.send(payload);
        Ok(())
    }

    pub fn drain_incoming(&self) -> Vec<EncryptedEnvelope> {
        let guard = self.inner.lock().unwrap();
        let Some(active) = guard.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Ok(env) = active.incoming_rx.try_recv() {
            out.push(env);
        }
        out
    }

    pub fn status(&self) -> TransportStatus {
        let guard = self.inner.lock().unwrap();
        match guard.as_ref() {
            Some(active) => TransportStatus {
                active: true,
                connected_brokers: active.connected_brokers.load(Ordering::Relaxed),
                total_brokers: active.total_brokers,
                topic: active.topic.clone(),
            },
            None => TransportStatus {
                active: false,
                connected_brokers: 0,
                total_brokers: DEFAULT_BROKERS.len(),
                topic: String::new(),
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn broker_loop(
    idx: usize,
    url: String,
    topic: String,
    hello_provider: HelloProvider,
    mut out_rx: broadcast::Receiver<Vec<u8>>,
    in_tx: Sender<EncryptedEnvelope>,
    mut stop_rx: watch::Receiver<bool>,
    connected_brokers: Arc<AtomicUsize>,
    seen: Arc<Mutex<SeenNonces>>,
) {
    loop {
        if *stop_rx.borrow() {
            break;
        }

        let hello_bytes = hello_provider()
            .and_then(|env| serde_json::to_vec(&env).ok())
            .unwrap_or_default();

        match run_broker_session(
            idx,
            &url,
            &topic,
            &hello_bytes,
            &mut out_rx,
            &in_tx,
            &mut stop_rx,
            &connected_brokers,
            &seen,
        )
        .await
        {
            Ok(()) => break,
            Err(err) => {
                if *stop_rx.borrow() {
                    break;
                }
                warn!(broker = %url, "mod-party WSS разрыв: {err} (повтор через 3с)");
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_broker_session(
    idx: usize,
    url: &str,
    topic: &str,
    hello_bytes: &[u8],
    out_rx: &mut broadcast::Receiver<Vec<u8>>,
    in_tx: &Sender<EncryptedEnvelope>,
    stop_rx: &mut watch::Receiver<bool>,
    connected_brokers: &Arc<AtomicUsize>,
    seen: &Arc<Mutex<SeenNonces>>,
) -> Result<()> {
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("mqtt"));

    let (ws_stream, _) = tokio::time::timeout(
        Duration::from_secs(8),
        tokio_tungstenite::connect_async(req),
    )
    .await
    .map_err(|_| anyhow!("таймаут подключения к брокеру"))??;

    let (mut ws_write, mut ws_read) = ws_stream.split();

    let mut rnd = [0u8; 4];
    OsRng.fill_bytes(&mut rnd);
    let client_id = format!(
        "opvs-{:02x}{:02x}{:02x}{:02x}-{idx}",
        rnd[0], rnd[1], rnd[2], rnd[3]
    );

    ws_write
        .send(Message::Binary(encode_connect(&client_id, 60)))
        .await?;

    let mut read_buf = Vec::with_capacity(4096);
    let mut connack_ok = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while !connack_ok {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("таймаут ожидания MQTT CONNACK");
        }
        let frame = tokio::time::timeout(deadline - now, ws_read.next())
            .await
            .map_err(|_| anyhow!("таймаут CONNACK"))?;
        match frame {
            Some(Ok(Message::Binary(data))) => {
                read_buf.extend_from_slice(data.as_ref());
                while let Some((header, body)) = extract_mqtt_packet(&mut read_buf)? {
                    if (header & 0xF0) == 0x20 {
                        if body.len() >= 2 && body[1] == 0 {
                            connack_ok = true;
                        } else {
                            bail!("брокер отклонил MQTT CONNECT: {body:?}");
                        }
                    }
                }
            }
            Some(Ok(Message::Close(_))) | None => bail!("соединение закрыто до CONNACK"),
            Some(Err(e)) => return Err(e.into()),
            _ => {}
        }
    }

    ws_write
        .send(Message::Binary(encode_subscribe(1, topic)))
        .await?;
    if !hello_bytes.is_empty() {
        ws_write
            .send(Message::Binary(encode_publish(topic, hello_bytes)))
            .await?;
    }

    connected_brokers.fetch_add(1, Ordering::Relaxed);
    info!(broker = %url, topic = %topic, "mod-party: WSS подключён");

    let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
    ping_interval.tick().await;
    let mut awaiting_pingresp = false;

    let session_res: Result<()> = loop {
        tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        let _ = ws_write.send(Message::Binary(vec![0xE0, 0x00])).await;
                        let _ = ws_write.close().await;
                        break Ok(());
                    }
                }
                _ = ping_interval.tick() => {
                    if awaiting_pingresp {
                        break Err(anyhow!("таймаут MQTT PINGRESP (зомби-сокет)"));
                    }
                    if let Err(e) = ws_write.send(Message::Binary(vec![0xC0, 0x00])).await {
                        break Err(e.into());
                    }
                    awaiting_pingresp = true;
                }
                out = out_rx.recv() => {
                    match out {
                        Ok(payload) => {
                            if let Err(e) = ws_write.send(Message::Binary(encode_publish(topic, &payload))).await {
                                break Err(e.into());
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "mod-party: пропущено исходящих сообщений WSS");
                        }
                        Err(broadcast::error::RecvError::Closed) => break Ok(()),
                    }
                }
                frame = ws_read.next() => {
                    match frame {
                        Some(Ok(Message::Binary(data))) => {
                            read_buf.extend_from_slice(data.as_ref());
                            while let Some((header, body)) = extract_mqtt_packet(&mut read_buf)? {
                                if (header & 0xF0) == 0xD0 {
                                    awaiting_pingresp = false;
                                } else if (header & 0xF0) == 0x30 {
                                    if let Some(payload) = parse_publish_payload(header, &body) {
                                        if let Ok(env) = serde_json::from_slice::<EncryptedEnvelope>(payload) {
                                            let dedup_key = format!("{}:{}", env.sender_id, env.nonce_b64);
                                            let is_new = seen
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .insert_if_new(dedup_key);
                                            if is_new {
                                                let _ = in_tx.send(env);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = ws_write.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        break Err(anyhow!("брокер закрыл WebSocket"));
                    }
                    Some(Err(e)) => break Err(e.into()),
                    _ => {}
                }
            }
        }
    };

    connected_brokers.fetch_sub(1, Ordering::Relaxed);
    session_res
}

// --- Минимальный кодек MQTT 3.1.1 (CONNECT / SUBSCRIBE / PUBLISH) ---

fn push_remaining_len(out: &mut Vec<u8>, mut len: usize) {
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
}

fn push_mqtt_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn encode_connect(client_id: &str, keepalive_sec: u16) -> Vec<u8> {
    let mut body = Vec::with_capacity(12 + client_id.len());
    push_mqtt_str(&mut body, "MQTT");
    body.push(4); // MQTT 3.1.1
    body.push(0x02); // Clean Session
    body.extend_from_slice(&keepalive_sec.to_be_bytes());
    push_mqtt_str(&mut body, client_id);

    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(0x10);
    push_remaining_len(&mut pkt, body.len());
    pkt.extend_from_slice(&body);
    pkt
}

fn encode_subscribe(packet_id: u16, topic: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(5 + topic.len());
    body.extend_from_slice(&packet_id.to_be_bytes());
    push_mqtt_str(&mut body, topic);
    body.push(0x00); // QoS 0

    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(0x82);
    push_remaining_len(&mut pkt, body.len());
    pkt.extend_from_slice(&body);
    pkt
}

fn encode_publish(topic: &str, payload: &[u8]) -> Vec<u8> {
    let rem_len = 2 + topic.len() + payload.len();
    let mut pkt = Vec::with_capacity(5 + rem_len);
    pkt.push(0x30); // PUBLISH QoS 0
    push_remaining_len(&mut pkt, rem_len);
    push_mqtt_str(&mut pkt, topic);
    pkt.extend_from_slice(payload);
    pkt
}

fn extract_mqtt_packet(buf: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let header = buf[0];
    let mut multiplier: usize = 1;
    let mut rem_len: usize = 0;
    let mut idx = 1usize;

    loop {
        if idx >= buf.len() {
            return Ok(None);
        }
        let encoded = buf[idx];
        rem_len += ((encoded & 0x7F) as usize) * multiplier;
        idx += 1;
        if (encoded & 0x80) == 0 {
            break;
        }
        multiplier *= 128;
        if multiplier > 128 * 128 * 128 {
            bail!("некорректный MQTT remaining length");
        }
    }

    if rem_len > MAX_MQTT_PACKET_LEN {
        bail!("MQTT-пакет превышает лимит {MAX_MQTT_PACKET_LEN} байт ({rem_len})");
    }

    let total_len = idx + rem_len;
    if buf.len() < total_len {
        return Ok(None);
    }

    let body = buf[idx..total_len].to_vec();
    buf.drain(0..total_len);
    Ok(Some((header, body)))
}

fn parse_publish_payload(header: u8, body: &[u8]) -> Option<&[u8]> {
    if body.len() < 2 {
        return None;
    }
    let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
    let mut offset = 2 + topic_len;
    let qos = (header >> 1) & 0x03;
    if qos > 0 {
        offset += 2;
    }
    if offset > body.len() {
        return None;
    }
    Some(&body[offset..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mqtt_publish_roundtrip_handles_multibyte_length() {
        let payload = vec![b'A'; 320];
        let mut raw = encode_publish("opvs/v1/room/OPVS-TEST", &payload);
        let (hdr, body) = extract_mqtt_packet(&mut raw).unwrap().unwrap();
        assert_eq!(hdr & 0xF0, 0x30);
        let extracted = parse_publish_payload(hdr, &body).unwrap();
        assert_eq!(extracted, payload.as_slice());
        assert!(raw.is_empty());
    }
}
