use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;

const MAX_VIDEO_PREBUF_CHUNKS: usize = 24;
const MAX_AUDIO_PREBUF_CHUNKS: usize = 8;
const LIVE_QUEUE_CAP: usize = 64;

struct ChannelSlot {
    max_prebuf: usize,
    prebuf: VecDeque<Bytes>,
    live_tx: Option<SyncSender<Bytes>>,
}

impl ChannelSlot {
    fn new(max_prebuf: usize) -> Self {
        Self {
            max_prebuf,
            prebuf: VecDeque::with_capacity(max_prebuf),
            live_tx: None,
        }
    }

    fn push(&mut self, chunk: Bytes) {
        if let Some(tx) = self.live_tx.as_ref() {
            match tx.try_send(chunk.clone()) {
                Ok(()) => return,
                Err(mpsc::TrySendError::Full(_)) => return,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.live_tx = None;
                }
            }
        }
        while self.prebuf.len() >= self.max_prebuf {
            self.prebuf.pop_front();
        }
        self.prebuf.push_back(chunk);
    }

    fn attach_client(&mut self) -> (Vec<Bytes>, Receiver<Bytes>) {
        let (tx, rx) = mpsc::sync_channel::<Bytes>(LIVE_QUEUE_CAP);
        let initial: Vec<Bytes> = self.prebuf.drain(..).collect();
        self.live_tx = Some(tx);
        (initial, rx)
    }

    fn clear(&mut self) {
        self.prebuf.clear();
        self.live_tx = None;
    }
}

struct SinkShared {
    video: Mutex<ChannelSlot>,
    audio: Mutex<ChannelSlot>,
    stop: AtomicBool,
}

/// Локальный HTTP/1.0 loopback-сервер на стороне гостя: отдаёт принятый по WebRTC MPEG-TS напрямую в `libmpv`.
pub struct LoopbackSink {
    port: u16,
    shared: Arc<SinkShared>,
    accept_thread: Option<JoinHandle<()>>,
}

impl LoopbackSink {
    pub fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .context("Не удалось поднять локальный HTTP loopback-приёмник")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let shared = Arc::new(SinkShared {
            video: Mutex::new(ChannelSlot::new(MAX_VIDEO_PREBUF_CHUNKS)),
            audio: Mutex::new(ChannelSlot::new(MAX_AUDIO_PREBUF_CHUNKS)),
            stop: AtomicBool::new(false),
        });

        let shared_cl = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name("opvs-stream-sink".into())
            .spawn(move || run_accept_loop(listener, shared_cl))
            .context("Не удалось запустить поток LoopbackSink")?;

        Ok(Self {
            port,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn video_url(&self) -> String {
        format!("http://127.0.0.1:{}/video.ts", self.port)
    }

    pub fn audio_url(&self) -> String {
        format!("http://127.0.0.1:{}/audio.ts", self.port)
    }

    pub fn push_video(&self, chunk: Bytes) {
        self.shared
            .video
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(chunk);
    }

    pub fn push_audio(&self, chunk: Bytes) {
        self.shared
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(chunk);
    }

    pub fn reset(&self) {
        self.shared
            .video
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.shared
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn reset_audio(&self) {
        self.shared
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.reset();
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LoopbackSink {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_accept_loop(listener: TcpListener, shared: Arc<SinkShared>) {
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let s = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name("opvs-sink-client".into())
                    .spawn(move || handle_http_client(stream, s));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn handle_http_client(mut stream: TcpStream, shared: Arc<SinkShared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let mut req_buf = [0u8; 1024];
    let n = match stream.read(&mut req_buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&req_buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    let slot_lock = if path.starts_with("/audio") {
        &shared.audio
    } else if path.starts_with("/video") || path == "/" {
        &shared.video
    } else {
        let _ = stream.write_all(b"HTTP/1.0 404 Not Found\r\nConnection: close\r\n\r\n");
        return;
    };

    let hdr = b"HTTP/1.0 200 OK\r\nContent-Type: video/mp2t\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if method.eq_ignore_ascii_case("HEAD") {
        let _ = stream.write_all(hdr);
        return;
    }

    // Привязываем клиента ДО отправки 200 OK, чтобы reset() не проскочил мимо attach_client()
    let (initial, rx) = slot_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .attach_client();
    if stream.write_all(hdr).is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    for chunk in initial {
        if stream.write_all(&chunk).is_err() {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }

    while !shared.stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(chunk) => {
                if stream.write_all(&chunk).is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = stream.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{TS_PACKET_SIZE, TS_SYNC_BYTE};

    #[test]
    fn loopback_sink_serves_http_mpegts_stream() {
        let mut sink = LoopbackSink::start().unwrap();
        let mut sample = vec![0x11u8; TS_PACKET_SIZE * 2];
        sample[0] = TS_SYNC_BYTE;
        sample[TS_PACKET_SIZE] = TS_SYNC_BYTE;

        sink.push_video(Bytes::from(sample.clone()));

        let addr = sink
            .video_url()
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        let mut client = TcpStream::connect(&addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(b"GET /video.ts HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();

        let mut received = Vec::new();
        let mut tmp = [0u8; 2048];
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(n) = client.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&tmp[..n]);
                if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    if received.len() >= pos + 4 + sample.len() {
                        break;
                    }
                }
            }
        }

        sink.stop();

        let header_end = received
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP-заголовок не получен");
        let headers = String::from_utf8_lossy(&received[..header_end]);
        assert!(headers.contains("200 OK"));
        assert!(headers.contains("video/mp2t"));
        assert_eq!(
            &received[header_end + 4..header_end + 4 + sample.len()],
            sample.as_slice()
        );
    }

    #[test]
    fn reset_disconnects_old_client_and_caps_prebuf() {
        let mut sink = LoopbackSink::start().unwrap();

        // Превышаем лимит аудио-пребуфера — старые чанки должны вытесняться
        for i in 0..(MAX_AUDIO_PREBUF_CHUNKS + 4) {
            sink.push_audio(Bytes::from(vec![i as u8; 188]));
        }
        assert_eq!(
            sink.shared.audio.lock().unwrap().prebuf.len(),
            MAX_AUDIO_PREBUF_CHUNKS
        );

        let addr = sink
            .video_url()
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        let mut old_client = TcpStream::connect(&addr).unwrap();
        old_client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        old_client
            .write_all(b"GET /video.ts HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();

        // Ждём HTTP-заголовок, чтобы клиент гарантированно прицепился к каналу
        let mut hdr_buf = [0u8; 256];
        let n = old_client.read(&mut hdr_buf).unwrap();
        assert!(String::from_utf8_lossy(&hdr_buf[..n]).contains("200 OK"));

        // Сброс (как при seek хоста) должен немедленно закрыть старый поток
        sink.reset();
        let mut eof_buf = [0u8; 64];
        let mut saw_eof = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            match old_client.read(&mut eof_buf) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(saw_eof, "LoopbackSink::reset() не закрыл старый HTTP-поток");
        assert!(sink.shared.audio.lock().unwrap().prebuf.is_empty());

        sink.stop();
    }
}
