pub const EQ_BAND_COUNT: usize = 15;
pub const EQ_BAND_FREQS: [u32; EQ_BAND_COUNT] = [
    25, 40, 63, 100, 160, 250, 400, 630, 1000, 1600, 2500, 4000, 6300, 10000, 16000,
];
pub const EQ_PREAMP_LABEL: &str = "opvs_eq_pre";

const EQ_BAND_WIDTH_OCT: f32 = 0.67;
const FMT_LABEL: &str = "opvs_fmt";
const AUTOEQ_LABEL: &str = "opvs_autoeq";
const NORM_LABEL: &str = "opvs_norm";
const LIMITER_LABEL: &str = "opvs_lim";
const SAFETY_LIMITER: &str = "alimiter=level=0:limit=0.95:attack=5:release=60";

/// Возвращает метку узла полосы EQ в графе `libmpv` для живых `af-command`.
pub fn eq_band_label(idx: usize) -> String {
    format!("opvs_eq{idx}")
}

/// Нормализует усиление полосы EQ и исключает `-0.0` / `NaN`.
pub fn format_eq_gain(db: f32) -> String {
    if !db.is_finite() || db.abs() < 0.05 {
        "0.0".to_string()
    } else {
        format!("{:.1}", db.clamp(-12.0, 12.0))
    }
}

/// Считает защитный преамп для 15-полосного EQ по максимальному положительному подъёму.
pub fn compute_eq_auto_preamp_db(bands_db: &[f32; EQ_BAND_COUNT]) -> f32 {
    let mut max_boost = 0.0f32;
    for &g in bands_db {
        if g.is_finite() && g > max_boost {
            max_boost = g;
        }
    }
    if max_boost < 0.05 {
        0.0
    } else {
        -max_boost.clamp(0.0, 12.0)
    }
}

/// Переводит затухание в дБ (`-24..0`) в линейный коэффициент для `lavfi volume`.
pub fn db_to_linear_gain(db: f32) -> f32 {
    if !db.is_finite() {
        1.0
    } else {
        10.0_f32.powf(db.clamp(-24.0, 0.0) / 20.0)
    }
}

/// Живой снимок аудиотракта из `libmpv` для построения карточки Signal Path.
#[derive(Debug, Clone, Default)]
pub struct AudioPathSnapshot {
    pub source_codec: String,
    pub source_rate: u32,
    pub source_bits_hint: Option<u8>,
    pub source_channels: u8,
    pub output_rate: u32,
    pub output_format: String,
    pub output_device_id: String,
    pub output_device_label: String,
    pub current_ao: String,
    pub wasapi_exclusive: bool,
    pub soxr_enabled: bool,
    pub replaygain_mode: String,
    pub eq_active: bool,
    pub autoeq_name: Option<String>,
    pub normalization_active: bool,
    pub volume_pct: f32,
}

/// Определяет приблизительную битность по имени формата сэмплов в `libmpv`.
pub fn format_bits_hint(mpv_format: &str) -> Option<u8> {
    let f = mpv_format.trim().to_ascii_lowercase();
    if f.starts_with("u8") {
        Some(8)
    } else if f.starts_with("s16") {
        Some(16)
    } else if f.starts_with("s32") || f.starts_with("float") || f.starts_with("double") {
        Some(24)
    } else {
        None
    }
}

/// Формирует опции `audio-swresample-o` для `libmpv`: студийный ресемплер SoXR VHQ + TPDF-дизеринг.
pub fn build_swresample_opts(soxr_enabled: bool, audio_dither: bool) -> String {
    let dither = if audio_dither {
        "triangular_hp"
    } else {
        "none"
    };
    if soxr_enabled {
        format!("resampler=soxr,precision=28,dither_method={dither}")
    } else {
        format!("resampler=swr,dither_method={dither}")
    }
}

pub fn has_active_eq_bands(bands_db: &[f32; EQ_BAND_COUNT]) -> bool {
    bands_db.iter().any(|g| g.is_finite() && g.abs() >= 0.05)
}

/// Собирает полный именованный граф `af` для `libmpv`:
/// `@opvs_fmt` -> `@opvs_autoeq` -> `@opvs_eq_pre` (опционально) -> `@opvs_eq0..14` -> `@opvs_norm` -> `@opvs_lim`.
/// Когда все полосы EQ плоские (или включён `eq_bypass`), AutoEQ не задан и нормализация выключена,
/// возвращает пустую строку (полный bit-perfect обход без `lavfi`).
pub fn build_full_audio_filter_graph(
    bands_db: &[f32; EQ_BAND_COUNT],
    eq_auto_preamp: bool,
    eq_bypass: bool,
    autoeq_preamp_db: f32,
    autoeq_filters: &[String],
    normalize: bool,
) -> String {
    let clean_autoeq: Vec<&str> = autoeq_filters
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let autoeq_active = !eq_bypass && !clean_autoeq.is_empty();
    let eq_active = !eq_bypass && has_active_eq_bands(bands_db);

    if !autoeq_active && !eq_active && !normalize {
        return String::new();
    }

    let mut nodes: Vec<String> = Vec::with_capacity(EQ_BAND_COUNT + 5);
    // Переводим целочисленный PCM (FLAC/ALAC/WAV 16/24-bit) в planar float до первого фильтра,
    // иначе ffmpeg equalizer/lowshelf жёстко клиппит внутри biquad ещё до @opvs_lim.
    nodes.push(format!("@{FMT_LABEL}:lavfi=[aformat=sample_fmts=fltp]"));

    if autoeq_active {
        let mut aeq_parts: Vec<String> = Vec::with_capacity(clean_autoeq.len() + 1);
        let auto_preamp = if autoeq_preamp_db.is_finite() {
            autoeq_preamp_db.clamp(-24.0, 0.0)
        } else {
            0.0
        };
        if auto_preamp <= -0.1 {
            aeq_parts.push(format!("volume={auto_preamp:.1}dB"));
        }
        for f in &clean_autoeq {
            aeq_parts.push((*f).to_string());
        }
        nodes.push(format!("@{AUTOEQ_LABEL}:lavfi=[{}]", aeq_parts.join(",")));
    }

    if eq_active {
        if eq_auto_preamp {
            let pre_lin = db_to_linear_gain(compute_eq_auto_preamp_db(bands_db));
            nodes.push(format!("@{EQ_PREAMP_LABEL}:lavfi=[volume={pre_lin:.5}]"));
        }
        // Монтируем все 15 полос сразу: при перетаскивании ползунка обновляем `g` через `af-command`
        // без пересборки графа (включая проход через 0.0 dB).
        for (idx, (freq, gain)) in EQ_BAND_FREQS.iter().zip(bands_db.iter()).enumerate() {
            let g = format_eq_gain(*gain);
            nodes.push(format!(
                "@opvs_eq{idx}:lavfi=[equalizer=f={freq}:t=o:w={EQ_BAND_WIDTH_OCT:.2}:g={g}]"
            ));
        }
    }

    if normalize {
        // 1. Вытягиваем реально тихие записи (низкие пики + низкий RMS)
        // 2. Поднимаем плотность тихих мастеров без потери атаки (значения линейные: 0.16 ≈ -16 dB, 1.8 ≈ +5.1 dB)
        nodes.push(format!(
            "@{NORM_LABEL}:lavfi=[dynaudnorm=f=150:g=15:p=0.95:m=12:r=0.50:c=1:t=0.015,acompressor=threshold=0.16:ratio=2.5:attack=15:release=180:knee=3.0:makeup=1.8:detection=rms:link=maximum]"
        ));
    }

    // Стабильный защитный лимитер всегда замыкает активную цепочку (не щёлкает при пересечении +0.5 dB).
    nodes.push(format!("@{LIMITER_LABEL}:lavfi=[{SAFETY_LIMITER}]"));
    nodes.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_graph_when_flat_or_bypassed_without_normalization() {
        assert_eq!(
            build_full_audio_filter_graph(&[0.0; EQ_BAND_COUNT], false, false, 0.0, &[], false),
            ""
        );

        let mut bands = [0.0; EQ_BAND_COUNT];
        bands[0] = 6.0;
        let autoeq = vec!["lowshelf=f=105.0:t=q:w=0.70:g=5.50".to_string()];
        assert_eq!(
            build_full_audio_filter_graph(&bands, true, true, -6.0, &autoeq, false),
            ""
        );

        let bypass_with_norm =
            build_full_audio_filter_graph(&bands, true, true, -6.0, &autoeq, true);
        assert!(bypass_with_norm.starts_with(
            "@opvs_fmt:lavfi=[aformat=sample_fmts=fltp],@opvs_norm:lavfi=[dynaudnorm="
        ));
        assert!(bypass_with_norm.contains("@opvs_lim:lavfi=[alimiter=level=0:limit=0.95"));
        assert!(!bypass_with_norm.contains("@opvs_eq"));
        assert!(!bypass_with_norm.contains("@opvs_autoeq"));
    }

    #[test]
    fn eq_graph_mounts_all_15_labeled_bands_and_optional_auto_preamp() {
        let mut bands = [0.0; EQ_BAND_COUNT];
        bands[0] = 6.0;
        bands[8] = -3.5;
        bands[14] = 20.0; // clamp до 12.0

        let no_pre = build_full_audio_filter_graph(&bands, false, false, 0.0, &[], false);
        assert!(!no_pre.contains("@opvs_eq_pre"));
        assert!(no_pre.starts_with("@opvs_fmt:lavfi=[aformat=sample_fmts=fltp],"));
        assert!(no_pre.contains("@opvs_eq0:lavfi=[equalizer=f=25:t=o:w=0.67:g=6.0]"));
        assert!(no_pre.contains("@opvs_eq1:lavfi=[equalizer=f=40:t=o:w=0.67:g=0.0]"));
        assert!(no_pre.contains("@opvs_eq8:lavfi=[equalizer=f=1000:t=o:w=0.67:g=-3.5]"));
        assert!(no_pre.contains("@opvs_eq14:lavfi=[equalizer=f=16000:t=o:w=0.67:g=12.0]"));
        assert!(
            no_pre.contains("@opvs_lim:lavfi=[alimiter=level=0:limit=0.95:attack=5:release=60]")
        );

        let with_pre = build_full_audio_filter_graph(&bands, true, false, 0.0, &[], false);
        let expected_pre = format!(
            "@opvs_eq_pre:lavfi=[volume={:.5}]",
            db_to_linear_gain(-12.0)
        );
        let i_fmt = with_pre.find("@opvs_fmt:").expect("format node");
        let i_pre = with_pre.find(&expected_pre).expect("auto preamp node");
        let i_eq0 = with_pre.find("@opvs_eq0:").expect("eq0 node");
        let i_lim = with_pre.find("@opvs_lim:").expect("limiter node");
        assert!(i_fmt < i_pre && i_pre < i_eq0 && i_eq0 < i_lim);
    }

    #[test]
    fn full_chain_orders_autoeq_preamp_eq_norm_and_limiter() {
        let mut bands = [0.0; EQ_BAND_COUNT];
        bands[2] = 3.0;
        let autoeq = vec![
            "lowshelf=f=105.0:t=q:w=0.70:g=5.50".to_string(),
            "equalizer=f=2400.0:t=q:w=1.80:g=-2.00".to_string(),
        ];
        let af = build_full_audio_filter_graph(&bands, true, false, -6.0, &autoeq, true);

        let i_fmt = af
            .find("@opvs_fmt:lavfi=[aformat=sample_fmts=fltp]")
            .expect("format node");
        let i_auto = af
            .find("@opvs_autoeq:lavfi=[volume=-6.0dB,lowshelf=f=105.0")
            .expect("autoeq node");
        let i_pre = af.find("@opvs_eq_pre:lavfi=[volume=").expect("preamp node");
        let i_eq = af
            .find("@opvs_eq0:lavfi=[equalizer=f=25:")
            .expect("eq0 node");
        let i_norm = af.find("@opvs_norm:lavfi=[dynaudnorm=").expect("norm node");
        let i_lim = af
            .find("@opvs_lim:lavfi=[alimiter=level=0")
            .expect("lim node");
        assert!(
            i_fmt < i_auto && i_auto < i_pre && i_pre < i_eq && i_eq < i_norm && i_norm < i_lim
        );
    }

    #[test]
    fn gain_formatting_and_preamp_handle_edge_cases() {
        assert_eq!(format_eq_gain(-0.04), "0.0");
        assert_eq!(format_eq_gain(0.04), "0.0");
        assert_eq!(format_eq_gain(f32::NAN), "0.0");
        assert_eq!(format_eq_gain(18.5), "12.0");
        assert_eq!(format_eq_gain(-18.5), "-12.0");
        assert_eq!(format_eq_gain(2.5), "2.5");

        let mut cuts = [0.0; EQ_BAND_COUNT];
        cuts[3] = -4.5;
        assert_eq!(compute_eq_auto_preamp_db(&cuts), 0.0);

        let mut boosts = [0.0; EQ_BAND_COUNT];
        boosts[0] = 3.5;
        boosts[5] = 7.0;
        assert_eq!(compute_eq_auto_preamp_db(&boosts), -7.0);
        assert!((db_to_linear_gain(0.0) - 1.0).abs() < 1e-5);
        assert!((db_to_linear_gain(-12.0) - 0.25119).abs() < 1e-4);
    }

    #[test]
    fn swresample_opts_cover_soxr_and_dither_combinations() {
        assert_eq!(
            build_swresample_opts(true, true),
            "resampler=soxr,precision=28,dither_method=triangular_hp"
        );
        assert_eq!(
            build_swresample_opts(true, false),
            "resampler=soxr,precision=28,dither_method=none"
        );
        assert_eq!(
            build_swresample_opts(false, true),
            "resampler=swr,dither_method=triangular_hp"
        );
        assert_eq!(
            build_swresample_opts(false, false),
            "resampler=swr,dither_method=none"
        );
    }
}
