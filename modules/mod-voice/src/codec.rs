use anyhow::{bail, Result};

/// 20 мс при 48 кГц (два 10 мс фрейма RNNoise).
pub const PACKET_SAMPLES: usize = 960;
const HEADER_LEN: usize = 8;
const FLAG_SPEAKING: u8 = 0x01;

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

#[derive(Debug, Clone)]
pub struct DecodedVoicePacket {
    pub seq: u16,
    pub speaking: bool,
    pub samples: Vec<f32>,
}

#[inline]
fn f32_to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

#[inline]
fn i16_to_f32(s: i16) -> f32 {
    (s as f32) / 32768.0
}

/// Упаковывает моно-фрейм f32 (48 кГц) в самодостаточный пакет IMA-ADPCM (~488 байт на 20 мс).
pub fn encode_packet(seq: u16, samples: &[f32], speaking: bool) -> Vec<u8> {
    if samples.is_empty() {
        return Vec::new();
    }
    let count = samples.len().min(u16::MAX as usize);
    let mut predictor = f32_to_i16(samples[0]) as i32;
    let mut index: i32 = 0;

    if count > 1 {
        let first_diff = (f32_to_i16(samples[1]) as i32 - predictor).abs();
        while index < 88 && STEP_TABLE[index as usize] < first_diff {
            index += 1;
        }
    }

    let nibble_bytes = count.saturating_sub(1).div_ceil(2);
    let mut out = Vec::with_capacity(HEADER_LEN + nibble_bytes);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(predictor as i16).to_le_bytes());
    out.push(index as u8);
    out.push(if speaking { FLAG_SPEAKING } else { 0 });
    out.extend_from_slice(&(count as u16).to_le_bytes());

    let mut pending_low: Option<u8> = None;
    for &sample in &samples[1..count] {
        let target = f32_to_i16(sample) as i32;
        let step = STEP_TABLE[index as usize];
        let mut diff = target - predictor;
        let mut nibble: u8 = 0;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut vpdiff = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            vpdiff += step;
        }
        if diff >= (step >> 1) {
            nibble |= 2;
            diff -= step >> 1;
            vpdiff += step >> 1;
        }
        if diff >= (step >> 2) {
            nibble |= 1;
            vpdiff += step >> 2;
        }

        if (nibble & 8) != 0 {
            predictor -= vpdiff;
        } else {
            predictor += vpdiff;
        }
        predictor = predictor.clamp(-32768, 32767);
        index = (index + INDEX_TABLE[nibble as usize] as i32).clamp(0, 88);

        if let Some(low) = pending_low.take() {
            out.push((low & 0x0F) | ((nibble & 0x0F) << 4));
        } else {
            pending_low = Some(nibble);
        }
    }
    if let Some(low) = pending_low {
        out.push(low & 0x0F);
    }

    out
}

/// Декодирует самодостаточный пакет IMA-ADPCM обратно в моно f32 (48 кГц).
pub fn decode_packet(data: &[u8]) -> Result<DecodedVoicePacket> {
    if data.len() < HEADER_LEN {
        bail!("Слишком короткий голосовой пакет ({} байт)", data.len());
    }
    let seq = u16::from_le_bytes([data[0], data[1]]);
    let mut predictor = i16::from_le_bytes([data[2], data[3]]) as i32;
    let mut index = (data[4] as i32).clamp(0, 88);
    let speaking = (data[5] & FLAG_SPEAKING) != 0;
    let count = u16::from_le_bytes([data[6], data[7]]) as usize;

    if count == 0 || count > 4800 {
        bail!("Некорректное число семплов в пакете: {count}");
    }
    let need_bytes = HEADER_LEN + count.saturating_sub(1).div_ceil(2);
    if data.len() < need_bytes {
        bail!("Усечённый голосовой пакет: {} < {need_bytes}", data.len());
    }

    let mut samples = Vec::with_capacity(count);
    samples.push(i16_to_f32(predictor as i16));

    let payload = &data[HEADER_LEN..need_bytes];
    for i in 0..(count - 1) {
        let byte = payload[i / 2];
        let nibble = if i % 2 == 0 {
            byte & 0x0F
        } else {
            (byte >> 4) & 0x0F
        };

        let step = STEP_TABLE[index as usize];
        let mut vpdiff = step >> 3;
        if (nibble & 4) != 0 {
            vpdiff += step;
        }
        if (nibble & 2) != 0 {
            vpdiff += step >> 1;
        }
        if (nibble & 1) != 0 {
            vpdiff += step >> 2;
        }
        if (nibble & 8) != 0 {
            predictor -= vpdiff;
        } else {
            predictor += vpdiff;
        }
        predictor = predictor.clamp(-32768, 32767);
        index = (index + INDEX_TABLE[nibble as usize] as i32).clamp(0, 88);
        samples.push(i16_to_f32(predictor as i16));
    }

    Ok(DecodedVoicePacket {
        seq,
        speaking,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_roundtrip_preserves_sine_with_high_snr() {
        let mut src = Vec::with_capacity(PACKET_SAMPLES);
        for i in 0..PACKET_SAMPLES {
            let t = (i as f32) * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
            src.push(t.sin() * 0.5);
        }

        let encoded = encode_packet(42, &src, true);
        assert_eq!(encoded.len(), HEADER_LEN + (PACKET_SAMPLES - 1).div_ceil(2));

        let decoded = decode_packet(&encoded).unwrap();
        assert_eq!(decoded.seq, 42);
        assert!(decoded.speaking);
        assert_eq!(decoded.samples.len(), PACKET_SAMPLES);

        let sig_pow: f64 = src.iter().map(|&x| (x as f64).powi(2)).sum();
        let err_pow: f64 = src
            .iter()
            .zip(decoded.samples.iter())
            .map(|(&a, &b)| ((a - b) as f64).powi(2))
            .sum();
        let snr_db = 10.0 * (sig_pow / err_pow.max(1e-12)).log10();
        assert!(snr_db > 30.0, "слишком низкий SNR: {snr_db:.1} dB");
    }
}
