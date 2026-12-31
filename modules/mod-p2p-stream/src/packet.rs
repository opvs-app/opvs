use anyhow::{bail, Result};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

pub const STREAM_MAGIC: [u8; 2] = *b"ZS";
pub const STREAM_PROTO_VERSION: u8 = 1;
pub const STREAM_HEADER_LEN: usize = 16;

pub const TS_PACKET_SIZE: usize = 188;
pub const TS_SYNC_BYTE: u8 = 0x47;
/// 80 * 188 = 15040 байт + 16 байт заголовка = 15056 байт (безопасно влезает в 16 КБ WebRTC SCTP).
pub const MAX_TS_PACKETS_PER_CHUNK: usize = 80;
pub const MAX_TS_CHUNK_BYTES: usize = MAX_TS_PACKETS_PER_CHUNK * TS_PACKET_SIZE;

pub const FLAG_DISCONTINUITY: u8 = 0x01;
pub const FLAG_EOF: u8 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketKind {
    VideoTs = 1,
    AudioTs = 2,
    MuxedTs = 3,
    Control = 4,
}

impl PacketKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::VideoTs),
            2 => Ok(Self::AudioTs),
            3 => Ok(Self::MuxedTs),
            4 => Ok(Self::Control),
            other => bail!("Неизвестный тип пакета стрима: {other}"),
        }
    }
}

/// Универсальный пакет P2P-стрима (готов к мульти-озвучке через `track_id` и гибриду Звезда + Relay через `hop`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPacket {
    pub kind: PacketKind,
    pub track_id: u16,
    pub hop: u8,
    pub flags: u8,
    pub seq: u32,
    pub payload: Bytes,
}

impl StreamPacket {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(STREAM_HEADER_LEN + self.payload.len());
        buf.put_slice(&STREAM_MAGIC);
        buf.put_u8(STREAM_PROTO_VERSION);
        buf.put_u8(self.kind as u8);
        buf.put_u16(self.track_id);
        buf.put_u8(self.hop);
        buf.put_u8(self.flags);
        buf.put_u32(self.seq);
        buf.put_u32(self.payload.len() as u32);
        buf.put_slice(&self.payload);
        buf.freeze()
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() < STREAM_HEADER_LEN {
            bail!("Слишком короткий пакет стрима: {} байт", raw.len());
        }
        if raw[0..2] != STREAM_MAGIC {
            bail!("Неверная сигнатура пакета стрима");
        }
        let ver = raw[2];
        if ver != STREAM_PROTO_VERSION {
            bail!("Неподдерживаемая версия протокола стрима: {ver}");
        }
        let kind = PacketKind::from_u8(raw[3])?;
        let track_id = u16::from_be_bytes([raw[4], raw[5]]);
        let hop = raw[6];
        let flags = raw[7];
        let seq = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let payload_len = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]) as usize;

        if raw.len() < STREAM_HEADER_LEN + payload_len {
            bail!(
                "Обрезанный payload пакета стрима: ожидалось {}, есть {}",
                payload_len,
                raw.len() - STREAM_HEADER_LEN
            );
        }

        let payload =
            Bytes::copy_from_slice(&raw[STREAM_HEADER_LEN..STREAM_HEADER_LEN + payload_len]);
        Ok(Self {
            kind,
            track_id,
            hop,
            flags,
            seq,
            payload,
        })
    }
}

/// Режет сырой байтовый поток MPEG-TS на выровненные чанки строго кратные 188 байт с синхробайтом `0x47`.
#[derive(Default)]
pub struct TsChunker {
    buf: Vec<u8>,
}

impl TsChunker {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(MAX_TS_CHUNK_BYTES * 2),
        }
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    pub fn reset(&mut self) {
        self.buf.clear();
    }

    pub fn push_bytes(&mut self, data: &[u8]) -> Vec<Bytes> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();

        loop {
            if !self.align_to_sync() {
                break;
            }
            let whole_packets = self.buf.len() / TS_PACKET_SIZE;
            if whole_packets == 0 {
                break;
            }
            let take_packets = whole_packets.min(MAX_TS_PACKETS_PER_CHUNK);
            let take_bytes = take_packets * TS_PACKET_SIZE;
            let chunk = Bytes::copy_from_slice(&self.buf[..take_bytes]);
            self.buf.drain(..take_bytes);
            out.push(chunk);
        }

        out
    }

    /// Сдвигает буфер до первого валидного TS-синхробайта `0x47`.
    fn align_to_sync(&mut self) -> bool {
        if self.buf.len() < TS_PACKET_SIZE {
            return false;
        }
        if self.buf[0] == TS_SYNC_BYTE
            && (self.buf.len() <= TS_PACKET_SIZE || self.buf[TS_PACKET_SIZE] == TS_SYNC_BYTE)
        {
            return true;
        }

        let limit = self.buf.len().saturating_sub(TS_PACKET_SIZE);
        for i in 0..=limit {
            if self.buf[i] == TS_SYNC_BYTE {
                let next_ok = i + TS_PACKET_SIZE >= self.buf.len()
                    || self.buf[i + TS_PACKET_SIZE] == TS_SYNC_BYTE;
                if next_ok {
                    if i > 0 {
                        self.buf.drain(..i);
                    }
                    return self.buf.len() >= TS_PACKET_SIZE;
                }
            }
        }

        // Синхробайт не найден — оставляем хвост на случай границы следующего чтения
        let keep = self.buf.len().min(TS_PACKET_SIZE - 1);
        let drop_n = self.buf.len() - keep;
        if drop_n > 0 {
            self.buf.drain(..drop_n);
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAudioTrack {
    pub id: i64,
    pub label: String,
}

/// Управляющие сообщения стрима (передаются внутри `PacketKind::Control`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StreamControl {
    /// Хост сообщает гостям параметры раздачи и доступные дорожки озвучки.
    StreamMeta {
        title: String,
        codec_label: String,
        duration: f64,
        start_sec: f64,
        multi_audio: bool,
        tracks: Vec<RemoteAudioTrack>,
    },
    /// Гость запрашивает переключение аудиодорожки на лету (режим мульти-озвучки).
    SelectAudioTrack { track_id: i64 },
    /// Задел для гибридной топологии (Звезда -> P2P Relay-дерево при росте зрителей).
    RelayAssign {
        parent_peer_id: Option<String>,
        child_peer_ids: Vec<String>,
    },
    /// Хост перематывает или сбрасывает поток (гость сбрасывает буфер).
    StreamReset { start_sec: f64 },
    /// Хост поставил/снял паузу (гость синхронно ставит/снимает паузу).
    StreamPaused { paused: bool },
    /// Хост остановил раздачу.
    StreamStopped,
}

impl StreamControl {
    pub fn into_packet(&self, seq: u32) -> Result<StreamPacket> {
        let json = serde_json::to_vec(self)?;
        Ok(StreamPacket {
            kind: PacketKind::Control,
            track_id: 0,
            hop: 0,
            flags: 0,
            seq,
            payload: Bytes::from(json),
        })
    }

    pub fn from_packet(pkt: &StreamPacket) -> Result<Self> {
        if pkt.kind != PacketKind::Control {
            bail!("Ожидался Control-пакет, получен {:?}", pkt.kind);
        }
        Ok(serde_json::from_slice(&pkt.payload)?)
    }
}

/// Извлекает первый найденный 33-битный PCR (90 кГц) из выровненного TS-чанка в миллисекундах.
pub fn extract_ts_pcr_ms(ts_chunk: &[u8]) -> Option<u64> {
    for pkt in ts_chunk.as_chunks::<TS_PACKET_SIZE>().0 {
        if pkt[0] != TS_SYNC_BYTE {
            continue;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc != 2 && afc != 3 {
            continue;
        }
        let af_len = pkt[4] as usize;
        if af_len < 7 || 5 + af_len > TS_PACKET_SIZE {
            continue;
        }
        let pcr_flag = (pkt[5] & 0x10) != 0;
        if !pcr_flag {
            continue;
        }
        let pcr_base = ((pkt[6] as u64) << 25)
            | ((pkt[7] as u64) << 17)
            | ((pkt[8] as u64) << 9)
            | ((pkt[9] as u64) << 1)
            | ((pkt[10] as u64) >> 7);
        return Some(pcr_base / 90);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_packet_json_roundtrip() {
        let ctrl = StreamControl::StreamMeta {
            title: "Sample Series S3 - 01.mkv".into(),
            codec_label: "NVENC HEVC 10-bit".into(),
            duration: 1440.5,
            start_sec: 12.0,
            multi_audio: true,
            tracks: vec![
                RemoteAudioTrack {
                    id: 1,
                    label: "[rus] Дубляж".into(),
                },
                RemoteAudioTrack {
                    id: 2,
                    label: "[jpn] Оригинал".into(),
                },
            ],
        };
        let pkt = ctrl.into_packet(7).unwrap();
        let raw = pkt.encode();
        let decoded_pkt = StreamPacket::decode(&raw).unwrap();
        let decoded_ctrl = StreamControl::from_packet(&decoded_pkt).unwrap();
        assert_eq!(decoded_ctrl, ctrl);
    }

    #[test]
    fn extract_ts_pcr_reads_90khz_clock_accurately() {
        let mut ts = [0u8; TS_PACKET_SIZE];
        ts[0] = TS_SYNC_BYTE;
        ts[3] = 0x20; // adaptation field only
        ts[4] = 7; // adaptation field length
        ts[5] = 0x10; // PCR flag
                      // 1500 ms * 90 = 135_000 ticks
        let base: u64 = 135_000;
        ts[6] = ((base >> 25) & 0xFF) as u8;
        ts[7] = ((base >> 17) & 0xFF) as u8;
        ts[8] = ((base >> 9) & 0xFF) as u8;
        ts[9] = ((base >> 1) & 0xFF) as u8;
        ts[10] = (((base & 1) << 7) as u8) | 0x7E;
        assert_eq!(extract_ts_pcr_ms(&ts), Some(1500));
    }

    #[test]
    fn packet_encode_decode_roundtrip() {
        let pkt = StreamPacket {
            kind: PacketKind::AudioTs,
            track_id: 3,
            hop: 1,
            flags: FLAG_DISCONTINUITY,
            seq: 42,
            payload: Bytes::from_static(&[0x47, 0x01, 0x02, 0x03]),
        };

        let encoded = pkt.encode();
        assert_eq!(encoded.len(), STREAM_HEADER_LEN + 4);
        let decoded = StreamPacket::decode(&encoded).unwrap();
        assert_eq!(decoded, pkt);
    }

    #[test]
    fn packet_decode_rejects_corrupted_or_truncated() {
        assert!(StreamPacket::decode(&[0u8; 4]).is_err());

        let mut bad = StreamPacket {
            kind: PacketKind::VideoTs,
            track_id: 0,
            hop: 0,
            flags: 0,
            seq: 1,
            payload: Bytes::from_static(&[1, 2, 3]),
        }
        .encode()
        .to_vec();
        bad[0] = b'X';
        assert!(StreamPacket::decode(&bad).is_err());
    }

    #[test]
    fn ts_chunker_aligns_188_bytes_and_resyncs_garbage() {
        let mut raw = vec![0xAA, 0xBB, 0xCC, 0xDD]; // мусор до синхробайта
        for i in 0u8..95 {
            let mut pkt = vec![i; TS_PACKET_SIZE];
            pkt[0] = TS_SYNC_BYTE;
            raw.extend_from_slice(&pkt);
        }

        let mut chunker = TsChunker::new();
        let mut chunks = Vec::new();
        // Подаём неровными кусками по 500 байт
        for part in raw.chunks(500) {
            chunks.extend(chunker.push_bytes(part));
        }

        let total_bytes: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total_bytes, 95 * TS_PACKET_SIZE);
        assert_eq!(chunker.buffered_len(), 0);
        for c in &chunks {
            assert!(c.len() <= MAX_TS_CHUNK_BYTES);
            assert_eq!(c.len() % TS_PACKET_SIZE, 0);
            assert_eq!(c[0], TS_SYNC_BYTE);
            for ts_pkt in c.as_chunks::<TS_PACKET_SIZE>().0 {
                assert_eq!(ts_pkt[0], TS_SYNC_BYTE);
            }
        }
    }
}
