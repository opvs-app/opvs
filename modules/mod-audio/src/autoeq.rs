use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParametricFilterKind {
    Peaking,
    LowShelf,
    HighShelf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParametricBand {
    pub enabled: bool,
    pub kind: ParametricFilterKind,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AutoEqProfile {
    pub name: String,
    pub preamp_db: f32,
    pub bands: Vec<ParametricBand>,
}

impl AutoEqProfile {
    /// Возвращает безопасный преамп (<= 0 dB): учитывает и заданный `Preamp`, и пик полос.
    pub fn effective_preamp_db(&self) -> f32 {
        let max_boost = self
            .bands
            .iter()
            .filter(|b| b.enabled && b.gain_db.is_finite() && b.gain_db > 0.0)
            .map(|b| b.gain_db)
            .fold(0.0f32, f32::max);

        let declared = if self.preamp_db.is_finite() {
            self.preamp_db.min(0.0)
        } else {
            0.0
        };
        declared.min(-max_boost).clamp(-24.0, 0.0)
    }

    /// Конвертирует активные полосы профиля в список `lavfi`-фильтров для `libmpv`.
    pub fn to_lavfi_filters(&self) -> Vec<String> {
        let mut out = Vec::new();
        for b in &self.bands {
            if !b.enabled
                || !b.freq_hz.is_finite()
                || !b.gain_db.is_finite()
                || !b.q.is_finite()
                || b.gain_db.abs() < 0.05
            {
                continue;
            }
            let f = b.freq_hz.clamp(20.0, 22_000.0);
            let g = b.gain_db.clamp(-18.0, 18.0);
            let q = b.q.clamp(0.1, 18.0);

            let filter = match b.kind {
                ParametricFilterKind::Peaking => {
                    format!("equalizer=f={f:.1}:t=q:w={q:.2}:g={g:.2}")
                }
                ParametricFilterKind::LowShelf => {
                    format!("lowshelf=f={f:.1}:t=q:w={q:.2}:g={g:.2}")
                }
                ParametricFilterKind::HighShelf => {
                    format!("highshelf=f={f:.1}:t=q:w={q:.2}:g={g:.2}")
                }
            };
            out.push(filter);
        }
        out
    }

    pub fn has_active_bands(&self) -> bool {
        self.bands
            .iter()
            .any(|b| b.enabled && b.gain_db.is_finite() && b.gain_db.abs() >= 0.05)
    }
}

fn parse_float(s: &str) -> Option<f32> {
    s.trim()
        .replace(',', ".")
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
}

/// Парсит стандартный файл AutoEQ / EqualizerAPO `ParametricEQ.txt`.
/// Пример:
/// `Preamp: -6.2 dB`
/// `Filter 1: ON LSC Fc 105 Hz Gain 4.5 dB Q 0.70`
/// `Filter 2: ON PK Fc 2350 Hz Gain -2.1 dB Q 1.85`
pub fn parse_autoeq_txt(name: &str, content: &str) -> Result<AutoEqProfile> {
    let mut preamp_db = 0.0f32;
    let mut bands = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }

        if let Some(rest) = line
            .strip_prefix("Preamp:")
            .or_else(|| line.strip_prefix("preamp:"))
        {
            if let Some(val) = rest.split_whitespace().next().and_then(parse_float) {
                preamp_db = val.clamp(-24.0, 12.0);
            }
            continue;
        }

        if line
            .as_bytes()
            .get(..6)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"filter"))
        {
            let Some((_, body)) = line.split_once(':') else {
                continue;
            };
            let tokens: Vec<&str> = body.split_whitespace().collect();
            if tokens.len() < 6 {
                continue;
            }

            let enabled = match tokens[0].to_ascii_uppercase().as_str() {
                "ON" => true,
                "OFF" => false,
                _ => continue,
            };

            let kind = match tokens[1].to_ascii_uppercase().as_str() {
                "PK" | "PEQ" => ParametricFilterKind::Peaking,
                "LSC" | "LS" | "LSQ" => ParametricFilterKind::LowShelf,
                "HSC" | "HS" | "HSQ" => ParametricFilterKind::HighShelf,
                _ => continue,
            };

            let mut freq_hz: Option<f32> = None;
            let mut gain_db: Option<f32> = None;
            let mut q: Option<f32> = None;

            let mut i = 2usize;
            while i < tokens.len() {
                match tokens[i].to_ascii_uppercase().as_str() {
                    "FC" if i + 1 < tokens.len() => {
                        freq_hz = parse_float(tokens[i + 1]);
                        i += 2;
                    }
                    "GAIN" if i + 1 < tokens.len() => {
                        gain_db = parse_float(tokens[i + 1]);
                        i += 2;
                    }
                    "Q" if i + 1 < tokens.len() => {
                        q = parse_float(tokens[i + 1]);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }

            if let (Some(f), Some(g)) = (freq_hz, gain_db) {
                let default_q = match kind {
                    ParametricFilterKind::Peaking => 1.41,
                    ParametricFilterKind::LowShelf | ParametricFilterKind::HighShelf => 0.71,
                };
                bands.push(ParametricBand {
                    enabled,
                    kind,
                    freq_hz: f.clamp(20.0, 22_000.0),
                    gain_db: g.clamp(-18.0, 18.0),
                    q: q.unwrap_or(default_q).clamp(0.1, 18.0),
                });
            }
        }
    }

    if bands.is_empty() {
        bail!("В файле AutoEQ не найдено ни одной поддерживаемой полосы (Filter ... PK/LSC/HSC)");
    }

    Ok(AutoEqProfile {
        name: if name.trim().is_empty() {
            "AutoEQ".into()
        } else {
            name.trim().to_string()
        },
        preamp_db,
        bands,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_autoeq_parametric_txt_and_builds_lavfi() {
        let sample = r#"
Preamp: -6.4 dB
Filter 1: ON LSC Fc 105 Hz Gain 5.8 dB Q 0.70
Filter 2: ON PK Fc 214 Hz Gain -2.3 dB Q 1.15
Filter 3: OFF PK Fc 1000 Hz Gain 4.0 dB Q 2.00
Filter 4: ON HSC Fc 10000 Hz Gain -1.5 dB Q 0.71
"#;
        let profile = parse_autoeq_txt("Sennheiser HD 600", sample).expect("parses autoeq");
        assert_eq!(profile.name, "Sennheiser HD 600");
        assert_eq!(profile.bands.len(), 4);
        assert!((profile.effective_preamp_db() - (-6.4)).abs() < 1e-4);

        let filters = profile.to_lavfi_filters();
        assert_eq!(filters.len(), 3); // OFF-полоса пропущена
        assert_eq!(filters[0], "lowshelf=f=105.0:t=q:w=0.70:g=5.80");
        assert_eq!(filters[1], "equalizer=f=214.0:t=q:w=1.15:g=-2.30");
        assert_eq!(filters[2], "highshelf=f=10000.0:t=q:w=0.71:g=-1.50");
    }

    #[test]
    fn clamps_missing_preamp_to_protect_against_clipping() {
        let sample = "Filter 1: ON PK Fc 60 Hz Gain 7.5 dB Q 1.00\n";
        let profile = parse_autoeq_txt("Bass", sample).unwrap();
        assert!((profile.effective_preamp_db() - (-7.5)).abs() < 1e-4);
    }
}
