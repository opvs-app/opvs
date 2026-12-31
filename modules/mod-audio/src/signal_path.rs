use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalQualityTier {
    /// Прямой побитовый тракт: WASAPI Exclusive, без ресемплинга и DSP.
    BitPerfect,
    /// Lossless / студийный тракт с прозрачной обработкой (soxr / ReplayGain / Exclusive).
    HighQuality,
    /// Активная пользовательская обработка (EQ, AutoEQ или нормализация).
    Processed,
    /// Обычный микшер ОС (WASAPI Shared) или lossy-источник.
    Standard,
}

impl SignalQualityTier {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::BitPerfect => "BIT-PERFECT",
            Self::HighQuality => "HI-FI",
            Self::Processed => "DSP",
            Self::Standard => "STANDARD",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalStage {
    pub label: String,
    pub detail: String,
    pub lossless: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SignalPathInput {
    pub source_codec: String,
    pub source_rate: u32,
    pub source_bits: Option<u8>,
    pub source_channels: u8,
    pub output_rate: u32,
    pub output_format: String,
    pub output_device: String,
    pub wasapi_exclusive: bool,
    pub soxr_enabled: bool,
    pub replaygain_mode: String,
    pub eq_active: bool,
    pub autoeq_name: Option<String>,
    pub normalization_active: bool,
    pub volume_pct: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalPath {
    pub tier: SignalQualityTier,
    pub summary: String,
    pub stages: Vec<SignalStage>,
}

pub fn is_lossless_codec(codec: &str) -> bool {
    let up = codec.trim().to_ascii_uppercase();
    matches!(
        up.as_str(),
        "FLAC"
            | "ALAC"
            | "WAV"
            | "PCM"
            | "AIFF"
            | "APE"
            | "WV"
            | "WAVPACK"
            | "DSD"
            | "DSF"
            | "DFF"
            | "TTA"
    ) || up.starts_with("PCM_")
        || up.starts_with("DSD_")
}

/// Строгий критерий Hi-Res AUDIO: lossless-кодек и (`> 48 kHz` или `>= 24-bit`).
pub fn is_hires_audio(codec: &str, sample_rate: u32, bit_depth: Option<u8>) -> bool {
    if !is_lossless_codec(codec) {
        return false;
    }
    sample_rate > 48_000 || bit_depth.unwrap_or(0) >= 24
}

fn format_rate_khz(rate: u32) -> String {
    if rate == 0 {
        return "—".into();
    }
    let khz = rate as f64 / 1000.0;
    if (khz - khz.round()).abs() < 0.05 {
        format!("{:.0} kHz", khz.round())
    } else {
        format!("{khz:.1} kHz")
    }
}

/// Строит прозрачную цепочку аудиосигнала (Signal Path) от источника до устройства вывода.
pub fn build_signal_path(input: &SignalPathInput) -> SignalPath {
    let mut stages = Vec::new();
    let src_lossless = is_lossless_codec(&input.source_codec);

    let bits_str = input
        .source_bits
        .map(|b| format!("{b}-bit "))
        .unwrap_or_default();
    let ch_str = match input.source_channels {
        1 => "Mono",
        2 => "Stereo",
        n if n > 2 => "Multi",
        _ => "",
    };
    let src_detail = format!(
        "{} {}{}{}",
        if input.source_codec.is_empty() {
            "AUDIO"
        } else {
            &input.source_codec
        },
        bits_str,
        format_rate_khz(input.source_rate),
        if ch_str.is_empty() {
            String::new()
        } else {
            format!(" · {ch_str}")
        }
    )
    .trim()
    .to_string();

    stages.push(SignalStage {
        label: "Источник".into(),
        detail: src_detail,
        lossless: src_lossless,
    });

    let rg_active = matches!(input.replaygain_mode.as_str(), "track" | "album");
    if rg_active {
        stages.push(SignalStage {
            label: "ReplayGain".into(),
            detail: if input.replaygain_mode == "album" {
                "Album Gain (no-clip)".into()
            } else {
                "Track Gain (no-clip)".into()
            },
            lossless: false,
        });
    }

    let dsp_active = input.eq_active || input.autoeq_name.is_some() || input.normalization_active;
    if let Some(ref name) = input.autoeq_name {
        stages.push(SignalStage {
            label: "AutoEQ".into(),
            detail: format!("Parametric · {name}"),
            lossless: false,
        });
    }
    if input.eq_active {
        stages.push(SignalStage {
            label: "Эквалайзер".into(),
            detail: "15-полосный + авто-преамп".into(),
            lossless: false,
        });
    }
    if input.normalization_active {
        stages.push(SignalStage {
            label: "Динамика".into(),
            detail: "Compressor + Limiter 0 dBFS".into(),
            lossless: false,
        });
    }

    let resampled =
        input.source_rate > 0 && input.output_rate > 0 && input.source_rate != input.output_rate;
    if resampled {
        stages.push(SignalStage {
            label: "Ресемплер".into(),
            detail: format!(
                "{} -> {} ({})",
                format_rate_khz(input.source_rate),
                format_rate_khz(input.output_rate),
                if input.soxr_enabled {
                    "SoXR VHQ"
                } else {
                    "SWResample"
                }
            ),
            lossless: false,
        });
    }

    let unity_volume = (input.volume_pct - 100.0).abs() <= 0.6;
    if !unity_volume && input.volume_pct > 0.0 {
        stages.push(SignalStage {
            label: "Громкость".into(),
            detail: format!("Цифровая {:.0}%", input.volume_pct),
            lossless: false,
        });
    }

    let out_rate = if input.output_rate > 0 {
        input.output_rate
    } else {
        input.source_rate
    };
    let mode_str = if input.wasapi_exclusive {
        "WASAPI Exclusive"
    } else {
        "WASAPI Shared"
    };
    let dev_suffix = if input.output_device.trim().is_empty() || input.output_device == "auto" {
        String::new()
    } else {
        format!(" · {}", input.output_device.trim())
    };
    let fmt_suffix = if input.output_format.trim().is_empty() {
        String::new()
    } else {
        format!(" · {}", input.output_format.trim())
    };
    stages.push(SignalStage {
        label: "Вывод".into(),
        detail: format!(
            "{mode_str} · {}{fmt_suffix}{dev_suffix}",
            format_rate_khz(out_rate)
        ),
        lossless: input.wasapi_exclusive && !resampled,
    });

    let bit_perfect =
        input.wasapi_exclusive && !dsp_active && !rg_active && !resampled && unity_volume;

    let tier = if bit_perfect {
        SignalQualityTier::BitPerfect
    } else if dsp_active {
        SignalQualityTier::Processed
    } else if input.wasapi_exclusive || (src_lossless && input.soxr_enabled) {
        SignalQualityTier::HighQuality
    } else {
        SignalQualityTier::Standard
    };

    let summary = format!(
        "{} · {} · {}",
        tier.badge(),
        format_rate_khz(out_rate),
        mode_str
    );

    SignalPath {
        tier,
        summary,
        stages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_bit_perfect_path_in_wasapi_exclusive() {
        let path = build_signal_path(&SignalPathInput {
            source_codec: "FLAC".into(),
            source_rate: 96_000,
            source_bits: Some(24),
            source_channels: 2,
            output_rate: 96_000,
            output_format: "s32".into(),
            output_device: "USB DAC".into(),
            wasapi_exclusive: true,
            soxr_enabled: true,
            replaygain_mode: "no".into(),
            eq_active: false,
            autoeq_name: None,
            normalization_active: false,
            volume_pct: 100.0,
        });
        assert_eq!(path.tier, SignalQualityTier::BitPerfect);
        assert_eq!(path.stages.len(), 2); // Источник -> Вывод
    }

    #[test]
    fn marks_processed_and_shows_soxr_when_resampled_with_autoeq() {
        let path = build_signal_path(&SignalPathInput {
            source_codec: "FLAC".into(),
            source_rate: 44_100,
            source_bits: Some(16),
            source_channels: 2,
            output_rate: 48_000,
            output_format: "floatp".into(),
            output_device: "Auto".into(),
            wasapi_exclusive: false,
            soxr_enabled: true,
            replaygain_mode: "album".into(),
            eq_active: false,
            autoeq_name: Some("HD 600".into()),
            normalization_active: false,
            volume_pct: 85.0,
        });
        assert_eq!(path.tier, SignalQualityTier::Processed);
        assert!(path
            .stages
            .iter()
            .any(|s| s.label == "Ресемплер" && s.detail.contains("SoXR")));
        assert!(path.stages.iter().any(|s| s.label == "AutoEQ"));
    }

    #[test]
    fn classifies_real_hires_audio_strictly() {
        // Реальный Hi-Res: lossless > 48 kHz или >= 24-bit
        assert!(is_hires_audio("FLAC", 96_000, Some(24)));
        assert!(is_hires_audio("FLAC", 44_100, Some(24)));
        assert!(is_hires_audio("FLAC", 88_200, Some(16)));
        assert!(is_hires_audio("pcm_s24le", 48_000, Some(24)));
        assert!(is_hires_audio("dsd_lsbf", 352_800, None));

        // Не Hi-Res: CD-качество lossless (16/44.1, 16/48) и любые lossy
        assert!(!is_hires_audio("FLAC", 44_100, Some(16)));
        assert!(!is_hires_audio("FLAC", 48_000, Some(16)));
        assert!(!is_hires_audio("MP3", 44_100, None));
        assert!(!is_hires_audio("OPUS", 48_000, Some(24)));
        assert!(!is_hires_audio("AAC", 96_000, Some(24)));
    }
}
