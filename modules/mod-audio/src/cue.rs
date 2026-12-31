use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct CueTrack {
    pub number: u32,
    pub title: String,
    pub performer: String,
    pub file_path: PathBuf,
    pub start_sec: f64,
    pub pregap_sec: Option<f64>,
    pub duration_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CueSheet {
    pub title: String,
    pub performer: String,
    pub genre: String,
    pub date: String,
    pub source_cue: PathBuf,
    pub tracks: Vec<CueTrack>,
}

impl CueSheet {
    /// Дополняет длительность последнего трека для каждого `FILE` по длительности аудиофайла.
    pub fn fill_last_track_durations<F>(&mut self, mut file_duration_sec: F)
    where
        F: FnMut(&Path) -> Option<f64>,
    {
        for track in &mut self.tracks {
            if track.duration_sec.is_none() {
                if let Some(total) = file_duration_sec(&track.file_path) {
                    if total > track.start_sec {
                        track.duration_sec = Some(total - track.start_sec);
                    }
                }
            }
        }
    }

    /// Возвращает уникальные пути аудиофайлов, на которые ссылается этот `.cue` (для дедупликации в медиатеке).
    pub fn referenced_audio_paths(&self) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for t in &self.tracks {
            let key = t.file_path.to_string_lossy().to_ascii_lowercase();
            if seen.insert(key) {
                out.push(t.file_path.clone());
            }
        }
        out
    }
}

/// Декодирует байты `.cue`: сначала UTF-8 (с удалением BOM), иначе Windows-1251.
pub fn decode_cue_text(bytes: &[u8]) -> String {
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(utf8) = std::str::from_utf8(stripped) {
        return utf8.to_string();
    }
    let (cow, _, _) = encoding_rs::WINDOWS_1251.decode(stripped);
    cow.into_owned()
}

/// Разбирает временную метку CUE `MM:SS:FF` (75 фреймов = 1 секунда).
pub fn parse_cue_time(raw: &str) -> Option<f64> {
    let mut parts = raw.trim().split(':');
    let mm: u64 = parts.next()?.parse().ok()?;
    let ss: u64 = parts.next()?.parse().ok()?;
    let ff: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || ss >= 60 || ff >= 75 {
        return None;
    }
    Some((mm * 60 + ss) as f64 + (ff as f64 / 75.0))
}

fn unquote_first(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        Some(&rest[..end])
    } else {
        trimmed.split_whitespace().next()
    }
}

fn unquote_rest(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Ищет реальный аудиофайл рядом с `.cue`. Если в `.cue` написано `Album.wav`, а на диске лежит `Album.flac` — подхватит его.
fn resolve_cue_audio_path(cue_dir: &Path, raw_file: &str) -> PathBuf {
    let direct = cue_dir.join(raw_file);
    if direct.exists() {
        return direct;
    }

    let file_name = Path::new(raw_file)
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(raw_file));
    let local = cue_dir.join(&file_name);
    if local.exists() {
        return local;
    }

    if let Some(stem) = file_name.file_stem().and_then(|s| s.to_str()) {
        const FALLBACK_EXTS: &[&str] = &[
            "flac", "wv", "ape", "wav", "m4a", "alac", "mp3", "ogg", "opus", "aiff",
        ];
        for ext in FALLBACK_EXTS {
            let cand = cue_dir.join(format!("{stem}.{ext}"));
            if cand.exists() {
                return cand;
            }
        }
        // Регистронезависимый поиск по папке (если имя отличается регистром)
        if let Ok(entries) = std::fs::read_dir(cue_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let matches_stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case(stem))
                    .unwrap_or(false);
                let is_audio = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(crate::is_audio_extension)
                    .unwrap_or(false);
                if matches_stem && is_audio {
                    return p;
                }
            }
        }
    }

    direct
}

#[derive(Debug)]
struct PendingTrack {
    number: u32,
    title: String,
    performer: String,
    file_path: PathBuf,
    index00: Option<f64>,
    index01: Option<f64>,
}

pub fn parse_cue_file(path: &Path) -> Result<CueSheet> {
    let bytes =
        std::fs::read(path).with_context(|| format!("Не удалось прочитать {}", path.display()))?;
    parse_cue_bytes(&bytes, path)
}

pub fn parse_cue_bytes(bytes: &[u8], cue_path: &Path) -> Result<CueSheet> {
    let text = decode_cue_text(bytes);
    let cue_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));

    let mut album_title = String::new();
    let mut album_performer = String::new();
    let mut genre = String::new();
    let mut date = String::new();

    let mut current_file: Option<PathBuf> = None;
    let mut pending: Vec<PendingTrack> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
        let rest = parts.next().unwrap_or("").trim();

        match cmd.as_str() {
            "REM" => {
                let mut rem_parts = rest.splitn(2, char::is_whitespace);
                let key = rem_parts.next().unwrap_or("").to_ascii_uppercase();
                let val = unquote_rest(rem_parts.next().unwrap_or(""));
                match key.as_str() {
                    "GENRE" if genre.is_empty() => genre = val,
                    "DATE" if date.is_empty() => date = val,
                    _ => {}
                }
            }
            "FILE" => {
                if let Some(fname) = unquote_first(rest) {
                    current_file = Some(resolve_cue_audio_path(cue_dir, fname));
                }
            }
            "TRACK" => {
                let mut t_parts = rest.split_whitespace();
                let num = t_parts
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or((pending.len() + 1) as u32);
                let kind = t_parts.next().unwrap_or("AUDIO");
                if !kind.eq_ignore_ascii_case("AUDIO") {
                    continue;
                }
                let file_path = current_file.clone().unwrap_or_else(|| {
                    let fallback_stem = cue_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("album");
                    resolve_cue_audio_path(cue_dir, &format!("{fallback_stem}.flac"))
                });
                pending.push(PendingTrack {
                    number: num,
                    title: String::new(),
                    performer: String::new(),
                    file_path,
                    index00: None,
                    index01: None,
                });
            }
            "TITLE" => {
                let val = unquote_rest(rest);
                if let Some(tr) = pending.last_mut() {
                    tr.title = val;
                } else {
                    album_title = val;
                }
            }
            "PERFORMER" => {
                let val = unquote_rest(rest);
                if let Some(tr) = pending.last_mut() {
                    tr.performer = val;
                } else {
                    album_performer = val;
                }
            }
            "INDEX" => {
                if let Some(tr) = pending.last_mut() {
                    let mut idx_parts = rest.split_whitespace();
                    let idx_num = idx_parts.next().unwrap_or("");
                    let ts = idx_parts.next().and_then(parse_cue_time);
                    if let Some(sec) = ts {
                        match idx_num {
                            "00" => tr.index00 = Some(sec),
                            "01" => tr.index01 = Some(sec),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if pending.is_empty() {
        bail!("В CUE-листе {} не найдено аудиодорожек", cue_path.display());
    }

    let mut tracks = Vec::with_capacity(pending.len());
    for i in 0..pending.len() {
        let cur = &pending[i];
        let start_sec = cur.index01.or(cur.index00).unwrap_or(0.0);

        let duration_sec = pending.get(i + 1).and_then(|next| {
            if next.file_path == cur.file_path {
                let next_start = next.index01.or(next.index00)?;
                if next_start > start_sec {
                    return Some(next_start - start_sec);
                }
            }
            None
        });

        let title = if cur.title.is_empty() {
            format!("Track {:02}", cur.number)
        } else {
            cur.title.clone()
        };
        let performer = if cur.performer.is_empty() {
            album_performer.clone()
        } else {
            cur.performer.clone()
        };

        tracks.push(CueTrack {
            number: cur.number,
            title,
            performer,
            file_path: cur.file_path.clone(),
            start_sec,
            pregap_sec: cur.index00,
            duration_sec,
        });
    }

    Ok(CueSheet {
        title: album_title,
        performer: album_performer,
        genre,
        date,
        source_cue: cue_path.to_path_buf(),
        tracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utf8_cue_with_durations_and_over_99_min() {
        let cue = r#"REM GENRE "Industrial Metal"
REM DATE 2016
PERFORMER "Sample Artist"
TITLE "Sample Album"
FILE "sample.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Rip & Tear"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Main Theme"
    INDEX 00 04:15:00
    INDEX 01 04:17:30
  TRACK 03 AUDIO
    TITLE "Bonus Live"
    INDEX 01 102:10:00
"#;
        let mut sheet =
            parse_cue_bytes(cue.as_bytes(), Path::new("music/sample.cue")).expect("cue parses");
        assert_eq!(sheet.performer, "Sample Artist");
        assert_eq!(sheet.title, "Sample Album");
        assert_eq!(sheet.date, "2016");
        assert_eq!(sheet.genre, "Industrial Metal");
        assert_eq!(sheet.tracks.len(), 3);

        assert!((sheet.tracks[0].start_sec - 0.0).abs() < 1e-6);
        assert!((sheet.tracks[0].duration_sec.unwrap() - 257.4).abs() < 1e-3);
        assert!((sheet.tracks[1].start_sec - 257.4).abs() < 1e-3);
        assert!((sheet.tracks[2].start_sec - (102.0 * 60.0 + 10.0)).abs() < 1e-3);
        assert_eq!(sheet.tracks[2].duration_sec, None);

        sheet.fill_last_track_durations(|_| Some(6400.0));
        assert!((sheet.tracks[2].duration_sec.unwrap() - 270.0).abs() < 1e-3);
        assert_eq!(sheet.referenced_audio_paths().len(), 1);
    }

    #[test]
    fn decodes_windows_1251_cyrillic_cue() {
        let text = "PERFORMER \"Ария\"\nTITLE \"Герой асфальта\"\nFILE \"aria.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"На службе силы зла\"\n    INDEX 01 00:00:00\n";
        let (encoded, _, _) = encoding_rs::WINDOWS_1251.encode(text);
        let sheet = parse_cue_bytes(&encoded, Path::new("aria/album.cue")).expect("cp1251 parses");
        assert_eq!(sheet.performer, "Ария");
        assert_eq!(sheet.title, "Герой асфальта");
        assert_eq!(sheet.tracks[0].title, "На службе силы зла");
    }

    #[test]
    fn resolves_wav_reference_to_existing_flac_sibling() {
        let dir = std::env::temp_dir().join(format!("opvs_cue_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let flac = dir.join("AlbumImage.flac");
        let cue_path = dir.join("AlbumImage.cue");
        std::fs::write(&flac, b"dummy").unwrap();

        let cue = "TITLE \"Test\"\nFILE \"AlbumImage.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n";
        let sheet = parse_cue_bytes(cue.as_bytes(), &cue_path).expect("parses");
        assert_eq!(sheet.tracks[0].file_path, flac);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
