use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayGainInfo {
    pub track_gain_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain_db: Option<f32>,
    pub album_peak: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct CoverArt {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub ambient_rgb: [u8; 3],
}

#[derive(Debug, Clone, Default)]
pub struct AudioMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub genre: String,
    pub year: Option<u32>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub codec: String,
    pub duration_sec: f64,
    pub sample_rate: u32,
    pub bit_depth: Option<u8>,
    pub channels: u8,
    pub bitrate_kbps: u32,
    pub replay_gain: ReplayGainInfo,
    pub cover: Option<CoverArt>,
}

fn parse_rg_number(raw: Option<&str>) -> Option<f32> {
    let s = raw?.trim();
    let token = s.split_whitespace().next()?;
    let cleaned = token
        .trim_end_matches("dB")
        .trim_end_matches("db")
        .trim_end_matches("DB")
        .replace(',', ".");
    cleaned.parse::<f32>().ok().filter(|v| v.is_finite())
}

fn parse_year_str(raw: Option<&str>) -> Option<u32> {
    let s = raw?.trim();
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 4 {
        digits[..4].parse::<u32>().ok()
    } else {
        None
    }
}

const CP1251_HIGH: [char; 128] = [
    'Ђ', 'Ѓ', '‚', 'ѓ', '„', '…', '†', '‡', '€', '‰', 'Љ', '‹', 'Њ', 'Ќ', 'Ћ', 'Џ', 'ђ', '‘', '’',
    '“', '”', '•', '–', '—', ' ', '™', 'љ', '›', 'њ', 'ќ', 'ћ', 'џ', '\u{00A0}', 'Ў', 'ў', 'Ј',
    '¤', 'Ґ', '¦', '§', 'Ё', '©', 'Є', '«', '¬', '\u{00AD}', '®', 'Ї', '°', '±', 'І', 'і', 'ґ',
    'µ', '¶', '·', 'ё', '№', 'є', '»', 'ј', 'Ѕ', 'ѕ', 'ї', 'А', 'Б', 'В', 'Г', 'Д', 'Е', 'Ж', 'З',
    'И', 'Й', 'К', 'Л', 'М', 'Н', 'О', 'П', 'Р', 'С', 'Т', 'У', 'Ф', 'Х', 'Ц', 'Ч', 'Ш', 'Щ', 'Ъ',
    'Ы', 'Ь', 'Э', 'Ю', 'Я', 'а', 'б', 'в', 'г', 'д', 'е', 'ж', 'з', 'и', 'й', 'к', 'л', 'м', 'н',
    'о', 'п', 'р', 'с', 'т', 'у', 'ф', 'х', 'ц', 'ч', 'ш', 'щ', 'ъ', 'ы', 'ь', 'э', 'ю', 'я',
];

fn is_cp1251_letter_cp(cp: u32) -> bool {
    matches!(cp, 0xC0..=0xFF | 0xA8 | 0xB8)
}

fn is_allowed_extra_punct(c: char) -> bool {
    matches!(
        c,
        '–' | '—' | '…' | '‘' | '’' | '“' | '”' | '•' | '™' | '€' | '№' | '«' | '»'
    )
}

/// Исправляет кракозябры MP3-тегов (`ÂÅÑü` -> `ВЕСь`), записанных в Windows-1251 под флагом Latin-1,
/// не затрагивая валидный UTF-8 (включая `Café`, `Über`, `Motörhead`, `Björk`).
pub fn fix_cp1251_mojibake(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.is_ascii() {
        return trimmed.to_string();
    }

    let mut has_high = false;
    for c in trimmed.chars() {
        let cp = c as u32;
        if (0x0400..=0x04FF).contains(&cp) {
            return trimmed.to_string();
        }
        if cp > 0xFF && !is_allowed_extra_punct(c) {
            return trimmed.to_string();
        }
        if is_cp1251_letter_cp(cp) {
            has_high = true;
        }
    }
    if !has_high {
        return trimmed.to_string();
    }

    // Ищем хотя бы одно «чистое» слово из >= 2 байт кириллицы без примеси ASCII-букв
    let mut found_mojibake_word = false;
    let mut tok_ascii = 0usize;
    let mut tok_cp1251 = 0usize;
    let mut tok_real_alpha = 0usize;

    let flush_token = |a: &mut usize, h: &mut usize, r: &mut usize, found: &mut bool| {
        if *a == 0 && *h >= 2 && *r >= 1 {
            *found = true;
        }
        *a = 0;
        *h = 0;
        *r = 0;
    };

    for c in trimmed.chars() {
        let cp = c as u32;
        if c.is_ascii_alphabetic() {
            tok_ascii += 1;
        } else if is_cp1251_letter_cp(cp) {
            tok_cp1251 += 1;
            if !matches!(cp, 0xA8 | 0xB8 | 0xD7 | 0xF7) {
                tok_real_alpha += 1;
            }
        } else {
            flush_token(
                &mut tok_ascii,
                &mut tok_cp1251,
                &mut tok_real_alpha,
                &mut found_mojibake_word,
            );
            if found_mojibake_word {
                break;
            }
        }
    }
    flush_token(
        &mut tok_ascii,
        &mut tok_cp1251,
        &mut tok_real_alpha,
        &mut found_mojibake_word,
    );

    if !found_mojibake_word {
        return trimmed.to_string();
    }

    let mut out = String::with_capacity(trimmed.len() * 2);
    for c in trimmed.chars() {
        let cp = c as u32;
        if (0x80..=0xFF).contains(&cp) {
            out.push(CP1251_HIGH[(cp - 0x80) as usize]);
        } else {
            out.push(c);
        }
    }
    out
}

fn format_file_type(ft: FileType) -> String {
    match ft {
        FileType::Flac => "FLAC".into(),
        FileType::Mpeg => "MP3".into(),
        FileType::Opus => "OPUS".into(),
        FileType::Vorbis => "VORBIS".into(),
        FileType::Wav => "WAV".into(),
        FileType::Aiff => "AIFF".into(),
        FileType::Ape => "APE".into(),
        FileType::Mp4 => "AAC/ALAC".into(),
        FileType::WavPack => "WV".into(),
        FileType::Mpc => "MPC".into(),
        FileType::Aac => "AAC".into(),
        other => format!("{other:?}").to_uppercase(),
    }
}

/// Вычисляет мягкий, но насыщенный акцентный цвет из RGBA-буфера обложки для ambient-фона.
pub fn extract_ambient_rgb(rgba: &[u8]) -> [u8; 3] {
    let mut sum_r = 0.0f64;
    let mut sum_g = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut weight_sum = 0.0f64;

    // Шагаем с прореживанием, чтобы не крутить все пиксели на больших обложках
    let pixel_count = rgba.len() / 4;
    let stride = (pixel_count / 1024).max(1);

    for idx in (0..pixel_count).step_by(stride) {
        let base = idx * 4;
        let r = rgba[base] as f64;
        let g = rgba[base + 1] as f64;
        let b = rgba[base + 2] as f64;
        let a = rgba[base + 3] as f64;
        if a < 128.0 {
            continue;
        }

        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        // Отсекаем почти чёрные и выжженно-белые участки
        if !(24.0..=235.0).contains(&luma) {
            continue;
        }

        let sat = if max_c > 0.0 {
            (max_c - min_c) / max_c
        } else {
            0.0
        };
        let w = 0.25 + sat * sat * 3.5;
        sum_r += r * w;
        sum_g += g * w;
        sum_b += b * w;
        weight_sum += w;
    }

    if weight_sum <= 0.0 {
        return [48, 56, 78];
    }

    let r = (sum_r / weight_sum).clamp(24.0, 210.0) as u8;
    let g = (sum_g / weight_sum).clamp(24.0, 210.0) as u8;
    let b = (sum_b / weight_sum).clamp(24.0, 210.0) as u8;
    [r, g, b]
}

fn decode_cover_bytes(bytes: &[u8], max_dim: u32) -> Option<CoverArt> {
    let img = image::load_from_memory(bytes).ok()?;
    let limit = max_dim.clamp(64, 1024);
    let resized = if img.width() > limit || img.height() > limit {
        img.thumbnail(limit, limit)
    } else {
        img
    };
    let rgba_img = resized.to_rgba8();
    let width = rgba_img.width();
    let height = rgba_img.height();
    let rgba = rgba_img.into_raw();
    let ambient_rgb = extract_ambient_rgb(&rgba);
    Some(CoverArt {
        width,
        height,
        rgba,
        ambient_rgb,
    })
}

/// Ищет файл обложки в папке рядом с аудиофайлом (cover/folder/front/album/artwork).
pub fn find_folder_cover(audio_path: &Path) -> Option<PathBuf> {
    let dir = audio_path.parent()?;
    let entries = std::fs::read_dir(dir).ok()?;

    const PRIORITY_STEMS: &[&str] = &["cover", "front", "folder", "album", "artwork", "albumart"];
    const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];

    let mut best: Option<(usize, PathBuf)> = None;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !IMAGE_EXTS.iter().any(|&ie| ie.eq_ignore_ascii_case(ext)) {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let stem_low = stem.to_ascii_lowercase();
        let rank = PRIORITY_STEMS
            .iter()
            .position(|&s| stem_low == s || stem_low.starts_with(s))
            .unwrap_or(PRIORITY_STEMS.len() + 1);

        if rank <= PRIORITY_STEMS.len() {
            match &best {
                Some((best_rank, _)) if *best_rank <= rank => {}
                _ => best = Some((rank, p)),
            }
        }
    }

    best.map(|(_, p)| p)
}

/// Читает метаданные, параметры аудиопотока, ReplayGain и обложку (встроенную или из папки).
pub fn read_audio_metadata(path: &Path, max_cover_dim: u32) -> Result<AudioMetadata> {
    let fallback_title = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());

    let tagged = Probe::open(path)
        .with_context(|| format!("Не удалось открыть аудиофайл {}", path.display()))?
        .guess_file_type()
        .with_context(|| format!("Не удалось определить формат {}", path.display()))?
        .read()
        .with_context(|| format!("Не удалось прочитать теги {}", path.display()))?;

    let props = tagged.properties();
    let mut meta = AudioMetadata {
        title: fallback_title,
        codec: format_file_type(tagged.file_type()),
        duration_sec: props.duration().as_secs_f64(),
        sample_rate: props.sample_rate().unwrap_or(0),
        bit_depth: props.bit_depth(),
        channels: props.channels().unwrap_or(0),
        bitrate_kbps: props
            .audio_bitrate()
            .or_else(|| props.overall_bitrate())
            .unwrap_or(0),
        ..AudioMetadata::default()
    };

    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        if let Some(t) = tag.title().filter(|s| !s.trim().is_empty()) {
            meta.title = fix_cp1251_mojibake(&t);
        }
        if let Some(a) = tag.artist().filter(|s| !s.trim().is_empty()) {
            meta.artist = fix_cp1251_mojibake(&a);
        }
        if let Some(al) = tag.album().filter(|s| !s.trim().is_empty()) {
            meta.album = fix_cp1251_mojibake(&al);
        }
        if let Some(aa) = tag
            .get_string(&ItemKey::AlbumArtist)
            .filter(|s| !s.trim().is_empty())
        {
            meta.album_artist = fix_cp1251_mojibake(aa);
        }
        if let Some(g) = tag.genre().filter(|s| !s.trim().is_empty()) {
            meta.genre = fix_cp1251_mojibake(&g);
        }
        meta.year = parse_year_str(
            tag.get_string(&ItemKey::Year)
                .or_else(|| tag.get_string(&ItemKey::RecordingDate)),
        );
        meta.track_number = tag.track();
        meta.track_total = tag.track_total();
        meta.disc_number = tag.disk();

        meta.replay_gain = ReplayGainInfo {
            track_gain_db: parse_rg_number(tag.get_string(&ItemKey::ReplayGainTrackGain)),
            track_peak: parse_rg_number(tag.get_string(&ItemKey::ReplayGainTrackPeak)),
            album_gain_db: parse_rg_number(tag.get_string(&ItemKey::ReplayGainAlbumGain)),
            album_peak: parse_rg_number(tag.get_string(&ItemKey::ReplayGainAlbumPeak)),
        };

        if max_cover_dim > 0 {
            let pic = tag
                .pictures()
                .iter()
                .find(|p| p.pic_type() == PictureType::CoverFront)
                .or_else(|| tag.pictures().first());
            if let Some(p) = pic {
                meta.cover = decode_cover_bytes(p.data(), max_cover_dim);
            }
        }
    }

    // Фолбэк на обложку в папке трека (cover.jpg / folder.png / ...)
    if meta.cover.is_none() && max_cover_dim > 0 {
        if let Some(cover_path) = find_folder_cover(path) {
            if let Ok(bytes) = std::fs::read(&cover_path) {
                meta.cover = decode_cover_bytes(&bytes, max_cover_dim);
            }
        }
    }

    Ok(meta)
}

/// Быстро извлекает только обложку аудиофайла (встроенную в теги или из папки альбома),
/// не вычисляя полные теги и свойства потока — используется для карточек Библиотеки.
pub fn read_audio_cover_only(path: &Path, max_cover_dim: u32) -> Option<CoverArt> {
    if max_cover_dim == 0 {
        return None;
    }

    let is_cue = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false);

    if !is_cue {
        if let Ok(probe) = Probe::open(path) {
            if let Ok(guessed) = probe.guess_file_type() {
                if let Ok(tagged) = guessed.read() {
                    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
                        let pic = tag
                            .pictures()
                            .iter()
                            .find(|p| p.pic_type() == PictureType::CoverFront)
                            .or_else(|| tag.pictures().first());
                        if let Some(p) = pic {
                            if let Some(cover) = decode_cover_bytes(p.data(), max_cover_dim) {
                                return Some(cover);
                            }
                        }
                    }
                }
            }
        }
    }

    let cover_path = find_folder_cover(path)?;
    let bytes = std::fs::read(&cover_path).ok()?;
    decode_cover_bytes(&bytes, max_cover_dim)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_cp1251_mojibake_without_breaking_latin_accents() {
        assert_eq!(fix_cp1251_mojibake("ÂÅÑü"), "ВЕСь");
        assert_eq!(
            fix_cp1251_mojibake("Pra (Killa'Gramm) — ÂÅÑü"),
            "Pra (Killa'Gramm) — ВЕСь"
        );
        assert_eq!(
            fix_cp1251_mojibake("Ìîã (Masta beatz prod.)"),
            "Мог (Masta beatz prod.)"
        );
        assert_eq!(fix_cp1251_mojibake("×óìà"), "Чума");
        assert_eq!(fix_cp1251_mojibake("¨æèê"), "Ёжик");

        // Западноевропейские теги и чистый UTF-8 остаются нетронутыми
        assert_eq!(
            fix_cp1251_mojibake("Motörhead — Ace of Spades"),
            "Motörhead — Ace of Spades"
        );
        assert_eq!(fix_cp1251_mojibake("Café del Mar"), "Café del Mar");
        assert_eq!(fix_cp1251_mojibake("Über Alles"), "Über Alles");
        assert_eq!(fix_cp1251_mojibake("Björk — Amélie"), "Björk — Amélie");
        assert_eq!(fix_cp1251_mojibake("ВЕСь — Уже UTF-8"), "ВЕСь — Уже UTF-8");
    }

    #[test]
    fn parses_replaygain_and_year_strings() {
        assert_eq!(parse_rg_number(Some("-7.42 dB")), Some(-7.42));
        assert_eq!(parse_rg_number(Some("+1.25db")), Some(1.25));
        assert_eq!(parse_rg_number(Some("0.988123")), Some(0.988123));
        assert_eq!(parse_rg_number(Some("invalid")), None);

        assert_eq!(parse_year_str(Some("2016-05-13")), Some(2016));
        assert_eq!(parse_year_str(Some("1999")), Some(1999));
        assert_eq!(parse_year_str(Some("ab")), None);
    }

    #[test]
    fn ambient_rgb_prefers_saturated_accent_over_gray() {
        // 80% тёмно-серого фона + 20% насыщенного красного
        let mut rgba = Vec::new();
        for _ in 0..80 {
            rgba.extend_from_slice(&[40, 40, 40, 255]);
        }
        for _ in 0..20 {
            rgba.extend_from_slice(&[200, 35, 30, 255]);
        }
        let rgb = extract_ambient_rgb(&rgba);
        assert!(
            rgb[0] > rgb[1] + 40 && rgb[0] > rgb[2] + 40,
            "ожидали красноватый акцент, получили {rgb:?}"
        );
    }

    #[test]
    fn read_audio_cover_only_finds_folder_cover_for_cue() {
        let dir = std::env::temp_dir().join(format!("opvs_cover_only_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cue_path = dir.join("album.cue");
        let cover_path = dir.join("cover.png");
        let _ = std::fs::write(&cue_path, "TITLE \"Test\"\n");

        let mut img = image::RgbaImage::new(8, 8);
        for px in img.pixels_mut() {
            *px = image::Rgba([180, 40, 60, 255]);
        }
        img.save(&cover_path).expect("save test cover.png");

        let cover = read_audio_cover_only(&cue_path, 256);
        let _ = std::fs::remove_dir_all(&dir);

        let cover = cover.expect("folder cover must be resolved for .cue");
        assert_eq!((cover.width, cover.height), (8, 8));
        assert_eq!(cover.rgba.len(), 8 * 8 * 4);
    }
}
