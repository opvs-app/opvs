use nnnoiseless::DenoiseState;

pub const VOICE_SAMPLE_RATE: u32 = 48_000;
pub const VOICE_FRAME_SIZE: usize = DenoiseState::FRAME_SIZE; // 480 семплов = 10 мс при 48 кГц

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DspConfig {
    pub rnnoise_enabled: bool,
    pub gate_enabled: bool,
    /// Порог шумового гейта в dBFS (обычно от -60.0 до -25.0).
    pub gate_threshold_db: f32,
    pub compressor_enabled: bool,
    /// Усиление микрофона (0.2..=2.5).
    pub input_gain: f32,
    pub ducking_enabled: bool,
    /// Минимальный множитель громкости плеера при речи (например, 0.35 = 35%).
    pub ducking_floor: f32,
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            rnnoise_enabled: true,
            gate_enabled: true,
            gate_threshold_db: -45.0,
            compressor_enabled: true,
            input_gain: 1.0,
            ducking_enabled: true,
            ducking_floor: 0.35,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameMetrics {
    /// Нормализованный уровень для индикатора микрофона в UI (0.0..=1.0).
    pub level: f32,
    /// Оценка вероятности голоса от RNNoise (0.0..=1.0).
    pub vad_prob: f32,
    pub gate_open: bool,
    pub speaking: bool,
}

/// Цепочка обработки микрофона: Gain -> RNNoise -> Noise Gate -> Soft Compressor -> Limiter.
pub struct VoiceDsp {
    denoiser: Box<DenoiseState<'static>>,
    gate_gain: f32,
    gate_hold_frames: u8,
    comp_env: f32,
    in_scaled: [f32; VOICE_FRAME_SIZE],
    out_scaled: [f32; VOICE_FRAME_SIZE],
}

impl Default for VoiceDsp {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceDsp {
    pub fn new() -> Self {
        Self {
            denoiser: DenoiseState::new(),
            gate_gain: 0.0,
            gate_hold_frames: 0,
            comp_env: 0.0,
            in_scaled: [0.0; VOICE_FRAME_SIZE],
            out_scaled: [0.0; VOICE_FRAME_SIZE],
        }
    }

    pub fn process_frame(
        &mut self,
        input: &[f32; VOICE_FRAME_SIZE],
        output: &mut [f32; VOICE_FRAME_SIZE],
        cfg: &DspConfig,
    ) -> FrameMetrics {
        let gain = cfg.input_gain.clamp(0.1, 3.0);

        // 1. Входной гейн + RNNoise (nnnoiseless работает в шкале i16: -32768..32767!)
        let vad_prob = if cfg.rnnoise_enabled {
            for (dst, &s) in self.in_scaled.iter_mut().zip(input.iter()) {
                *dst = (s * gain).clamp(-1.0, 1.0) * 32768.0;
            }
            let vad = self
                .denoiser
                .process_frame(&mut self.out_scaled, &self.in_scaled);
            for (dst, &s) in output.iter_mut().zip(self.out_scaled.iter()) {
                *dst = s / 32768.0;
            }
            vad
        } else {
            for (dst, &s) in output.iter_mut().zip(input.iter()) {
                *dst = (s * gain).clamp(-1.0, 1.0);
            }
            1.0
        };

        // 2. Расчёт RMS и dBFS для Noise Gate + индикатора уровня
        let sum_sq: f32 = output.iter().map(|s| s * s).sum();
        let rms = (sum_sq / (VOICE_FRAME_SIZE as f32)).sqrt();
        let db = 20.0 * rms.max(1e-7).log10();

        // 3. Noise Gate с плавным удержанием (~150 мс hold), чтобы не обрывать окончания слов
        let gate_open = if !cfg.gate_enabled {
            self.gate_gain = 1.0;
            true
        } else {
            let above_threshold = db >= cfg.gate_threshold_db;
            if above_threshold {
                self.gate_hold_frames = 15;
            } else if self.gate_hold_frames > 0 {
                self.gate_hold_frames -= 1;
            }

            let target = if above_threshold || self.gate_hold_frames > 0 {
                1.0
            } else {
                0.0
            };
            let coeff = if target > self.gate_gain { 0.45 } else { 0.10 };
            self.gate_gain += (target - self.gate_gain) * coeff;

            if self.gate_gain < 0.002 {
                self.gate_gain = 0.0;
            }
            self.gate_gain > 0.05
        };

        for s in output.iter_mut() {
            *s *= self.gate_gain;
        }

        // 4. Компрессор (выравнивает тихую речь и громкие пики) + мягкий лимитер
        if cfg.compressor_enabled && self.gate_gain > 0.0 {
            let threshold_db = -18.0f32;
            let ratio = 3.5f32;
            let makeup_linear = 1.35f32;

            for s in output.iter_mut() {
                let abs_s = s.abs();
                let env_coeff = if abs_s > self.comp_env { 0.08 } else { 0.004 };
                self.comp_env += (abs_s - self.comp_env) * env_coeff;

                let env_db = 20.0 * self.comp_env.max(1e-6).log10();
                let gain_reduction_db = if env_db > threshold_db {
                    (threshold_db - env_db) * (1.0 - 1.0 / ratio)
                } else {
                    0.0
                };
                let comp_gain = 10.0f32.powf(gain_reduction_db / 20.0) * makeup_linear;
                *s = (*s * comp_gain).tanh().clamp(-0.98, 0.98);
            }
        } else {
            for s in output.iter_mut() {
                *s = s.clamp(-0.98, 0.98);
            }
        }

        // Нормализованный уровень 0..1 для полоски микрофона в UI (-60 dB -> 0.0, -6 dB -> 1.0)
        let level = ((db + 60.0) / 54.0).clamp(0.0, 1.0) * self.gate_gain;
        let speaking = gate_open && db > cfg.gate_threshold_db && vad_prob >= 0.25;

        FrameMetrics {
            level,
            vad_prob,
            gate_open,
            speaking,
        }
    }
}

/// Плавно снижает множитель громкости видео при речи в войсе и возвращает обратно к 1.0.
pub fn step_ducking_multiplier(someone_speaking: bool, current: f32, cfg: &DspConfig) -> f32 {
    if !cfg.ducking_enabled {
        return 1.0;
    }
    let floor = cfg.ducking_floor.clamp(0.15, 0.9);
    let target = if someone_speaking { floor } else { 1.0 };
    // Быстрая атака (чтобы сразу слышать друга) и плавный возврат громкости фильма
    let coeff = if target < current { 0.45 } else { 0.14 };
    let next = current + (target - current) * coeff;
    if (next - target).abs() < 0.005 {
        target
    } else {
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_stays_gated_near_zero() {
        let mut dsp = VoiceDsp::new();
        let cfg = DspConfig::default();
        let input = [0.0001f32; VOICE_FRAME_SIZE];
        let mut output = [0.0f32; VOICE_FRAME_SIZE];

        let mut last = FrameMetrics::default();
        for _ in 0..20 {
            last = dsp.process_frame(&input, &mut output, &cfg);
        }

        assert!(!last.gate_open);
        assert!(!last.speaking);
        let peak = output.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak < 0.001, "ожидалась тишина, получено {peak}");
    }

    #[test]
    fn voice_signal_opens_gate_and_stays_within_limiter() {
        let mut dsp = VoiceDsp::new();
        let cfg = DspConfig {
            rnnoise_enabled: false,
            ..DspConfig::default()
        };
        let mut input = [0.0f32; VOICE_FRAME_SIZE];
        for (i, sample) in input.iter_mut().enumerate() {
            let phase =
                (i as f32) * 2.0 * std::f32::consts::PI * 300.0 / (VOICE_SAMPLE_RATE as f32);
            *sample = phase.sin() * 0.6;
        }
        let mut output = [0.0f32; VOICE_FRAME_SIZE];

        let mut last = FrameMetrics::default();
        for _ in 0..10 {
            last = dsp.process_frame(&input, &mut output, &cfg);
        }

        assert!(last.gate_open);
        assert!(last.speaking);
        assert!(last.level > 0.4);
        let peak = output.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak > 0.1 && peak <= 0.98);
    }

    #[test]
    fn ducking_drops_quickly_and_recovers_to_full() {
        let cfg = DspConfig::default();
        let mut mult = 1.0;
        for _ in 0..8 {
            mult = step_ducking_multiplier(true, mult, &cfg);
        }
        assert!(mult <= cfg.ducking_floor + 0.05);

        for _ in 0..40 {
            mult = step_ducking_multiplier(false, mult, &cfg);
        }
        assert!((mult - 1.0).abs() < 0.01);
    }
}
