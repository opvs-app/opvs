use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const AUTOEQ_INDEX_URL: &str =
    "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/master/results/INDEX.md";
pub const AUTOEQ_RESULTS_RAW_BASE: &str =
    "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/master/results/";
pub const AUTOEQ_CACHE_FORMAT_VERSION: u32 = 1;
pub const AUTOEQ_MAX_SEARCH_RESULTS: usize = 25;

const GITHUB_TREE_RESULTS_PREFIX: &str =
    "https://github.com/jaakkopasanen/AutoEq/tree/master/results/";
const GITHUB_BLOB_RESULTS_PREFIX: &str =
    "https://github.com/jaakkopasanen/AutoEq/blob/master/results/";
const MAX_PROFILE_NAME_CHARS: usize = 96;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoEqCatalogEntry {
    pub name: String,
    pub source: String,
    /// Декодированный относительный путь внутри `results/` (без `..` и ведущего `/`).
    pub rel_path: String,
    #[serde(skip)]
    search_key: String,
}

impl AutoEqCatalogEntry {
    pub fn new(name: String, source: String, rel_path: String) -> Self {
        let mut entry = Self {
            name,
            source,
            rel_path,
            search_key: String::new(),
        };
        entry.rebuild_search_key();
        entry
    }

    pub fn rebuild_search_key(&mut self) {
        self.search_key.clear();
        self.search_key.push_str(&self.name.to_lowercase());
        if !self.source.is_empty() {
            self.search_key.push(' ');
            self.search_key.push_str(&self.source.to_lowercase());
        }
    }

    /// Человекочитаемое уникальное имя для сохранения в `opvs_config.json` (до 96 символов).
    pub fn profile_name(&self) -> String {
        let full = if self.source.trim().is_empty() {
            self.name.trim().to_string()
        } else {
            format!("{} ({})", self.name.trim(), self.source.trim())
        };
        full.chars().take(MAX_PROFILE_NAME_CHARS).collect()
    }

    /// Формирует основной URL (`<Folder> ParametricEQ.txt`) и запасной (`ParametricEQ.txt` на случай 404).
    pub fn parametric_eq_urls(&self) -> Option<(String, Option<String>)> {
        let clean = normalize_rel_path(&self.rel_path)?;
        let encoded_dir = encode_rel_path(&clean);
        if clean.to_ascii_lowercase().ends_with(".txt") {
            return Some((format!("{AUTOEQ_RESULTS_RAW_BASE}{encoded_dir}"), None));
        }

        let dir_name = clean.rsplit('/').next()?.trim();
        if dir_name.is_empty() {
            return None;
        }
        let primary_file = percent_encode_segment(&format!("{dir_name} ParametricEQ.txt"));
        let fallback_file = "ParametricEQ.txt";
        Some((
            format!("{AUTOEQ_RESULTS_RAW_BASE}{encoded_dir}/{primary_file}"),
            Some(format!(
                "{AUTOEQ_RESULTS_RAW_BASE}{encoded_dir}/{fallback_file}"
            )),
        ))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoEqCatalogCache {
    pub format_version: u32,
    pub etag: Option<String>,
    pub updated_at_unix: u64,
    pub entries: Vec<AutoEqCatalogEntry>,
}

impl AutoEqCatalogCache {
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(mut cache) = serde_json::from_str::<Self>(&raw) else {
            return Self::default();
        };
        if cache.format_version != AUTOEQ_CACHE_FORMAT_VERSION || cache.entries.is_empty() {
            return Self::default();
        }
        cache
            .entries
            .retain(|e| normalize_rel_path(&e.rel_path).is_some());
        for entry in &mut cache.entries {
            entry.rebuild_search_key();
        }
        cache
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("json.tmp");
        let payload = serde_json::to_vec(self)?;
        if let Err(err) = fs::write(&tmp, payload) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        Ok(())
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Декодирует `%XX` байты URL-пути без замены `+` на пробел (важно для моделей вроде `56dB + ANC`).
pub fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Кодирует один сегмент пути по RFC 3986 (пробелы -> `%20`, `+` -> `%2B`, скобки -> `%28`/`%29`).
pub fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn encode_rel_path(rel_path: &str) -> String {
    rel_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn normalize_rel_path(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix(GITHUB_TREE_RESULTS_PREFIX) {
        s = rest;
    } else if let Some(rest) = s.strip_prefix(GITHUB_BLOB_RESULTS_PREFIX) {
        s = rest;
    } else if let Some(rest) = s.strip_prefix(AUTOEQ_RESULTS_RAW_BASE) {
        s = rest;
    } else if s.contains("://") {
        return None;
    }

    // Убираем возможные query/fragment хвосты
    if let Some(idx) = s.find(['?', '#']) {
        s = &s[..idx];
    }

    let decoded = percent_decode_path(s);
    let mut trimmed = decoded.trim().trim_start_matches("./").trim_matches('/');
    if let Some(rest) = trimmed.strip_prefix("results/") {
        trimmed = rest.trim_matches('/');
    }
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }

    let mut clean_segments = Vec::new();
    for seg in trimmed.split('/') {
        let seg = seg.trim();
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return None;
        }
        clean_segments.push(seg);
    }
    if clean_segments.is_empty() {
        return None;
    }
    let joined = clean_segments.join("/");
    let lower = joined.to_ascii_lowercase();
    if lower.ends_with(".md") || lower.ends_with(".png") || lower.ends_with(".csv") {
        return None;
    }
    Some(joined)
}

/// Читает Markdown-ссылку вида `[Label](href)` с поддержкой вложенных скобок внутри URL.
fn parse_markdown_link(input: &str) -> Option<(&str, &str, &str)> {
    let after_open = input.strip_prefix('[')?;
    let close_bracket = after_open.find("](")?;
    let label = after_open[..close_bracket].trim();
    let after_paren = &after_open[close_bracket + 2..];

    if let Some(angle) = after_paren.strip_prefix('<') {
        let end_angle = angle.find(">)")?;
        let href = angle[..end_angle].trim();
        let rest = &angle[end_angle + 2..];
        return Some((label, href, rest));
    }

    let mut depth = 0usize;
    let mut end_idx = None;
    for (idx, ch) in after_paren.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    end_idx = Some(idx);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let end = end_idx?;
    let href = after_paren[..end].trim();
    let rest = &after_paren[end + 1..];
    Some((label, href, rest))
}

fn clean_source_tail(raw_tail: &str, rel_path: &str) -> String {
    let tail = raw_tail.trim();
    let stripped = if tail
        .as_bytes()
        .get(..3)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"by "))
    {
        tail[3..].trim()
    } else {
        tail
    };
    let clean = stripped.trim_end_matches(&['.', ',', ';'][..]).trim();
    if !clean.is_empty() {
        return clean.to_string();
    }
    // Если после ссылки нет подписи источника — берём первую папку из rel_path (например, oratory1990)
    rel_path
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Парсит `results/INDEX.md` репозитория AutoEQ в отсортированный дедуплицированный список моделей.
pub fn parse_autoeq_index_md(markdown: &str) -> Vec<AutoEqCatalogEntry> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<AutoEqCatalogEntry> = Vec::new();

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        let body = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .map(str::trim);
        let Some(body) = body else { continue };
        let Some((label, href, tail)) = parse_markdown_link(body) else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let Some(rel_path) = normalize_rel_path(href) else {
            continue;
        };
        let dedup_key = rel_path.to_lowercase();
        if !seen.insert(dedup_key) {
            continue;
        }
        let source = clean_source_tail(tail, &rel_path);
        out.push(AutoEqCatalogEntry::new(label.to_string(), source, rel_path));
    }

    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.source.to_lowercase().cmp(&b.source.to_lowercase()))
    });
    out
}

/// Ищет модели в загруженном индексе по всем словам запроса с приоритетом точного/префиксного совпадения имени.
pub fn search_autoeq_entries<'a>(
    entries: &'a [AutoEqCatalogEntry],
    query: &str,
    limit: usize,
) -> Vec<&'a AutoEqCatalogEntry> {
    if limit == 0 || entries.is_empty() {
        return Vec::new();
    }
    let q_trim = query.trim().to_lowercase();
    if q_trim.is_empty() {
        return entries.iter().take(limit).collect();
    }

    let tokens: Vec<&str> = q_trim.split_whitespace().collect();
    type RankedEntry<'k1, 'k2, 'e> = ((u8, usize, &'k1 str, &'k2 str), &'e AutoEqCatalogEntry);
    let mut ranked: Vec<RankedEntry<'_, '_, 'a>> = Vec::new();

    for entry in entries {
        if !tokens.iter().all(|tok| entry.search_key.contains(tok)) {
            continue;
        }
        let name_low = entry.name.to_lowercase();
        let rank = if name_low == q_trim {
            0
        } else if name_low.starts_with(&q_trim) {
            1
        } else if name_low.contains(&q_trim) {
            2
        } else if tokens.iter().all(|tok| name_low.contains(tok)) {
            3
        } else {
            4
        };
        ranked.push(((rank, entry.name.len(), &entry.name, &entry.source), entry));
    }

    ranked.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ranked.into_iter().take(limit).map(|(_, e)| e).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_index_lines_with_parens_plus_and_filters_unsafe_links() {
        let md = r#"
# Index
- [Sennheiser HD 600](./oratory1990/over-ear/Sennheiser%20HD%20600) by oratory1990
- [Apple AirPods Pro 2 (56dB + ANC)](./rtings/in-ear/Apple%20AirPods%20Pro%202%20(56dB%20+%20ANC)) by Rtings on 5128
- [Duplicate HD 600](./oratory1990/over-ear/Sennheiser%20HD%20600) by oratory1990
- [Escape](../secrets/bad) by hacker
- [External](https://evil.example/a) by spam
- [Readme](./README.md)
* [Beyerdynamic DT 770 Pro (80 Ohm)](https://github.com/jaakkopasanen/AutoEq/tree/master/results/crinacle/over-ear/Beyerdynamic%20DT%20770%20Pro%20(80%20Ohm)) by crinacle
"#;
        let entries = parse_autoeq_index_md(md);
        assert_eq!(entries.len(), 3);

        let apple = entries
            .iter()
            .find(|e| e.name.contains("AirPods"))
            .expect("apple entry");
        assert_eq!(apple.source, "Rtings on 5128");
        assert_eq!(
            apple.rel_path,
            "rtings/in-ear/Apple AirPods Pro 2 (56dB + ANC)"
        );
        let (primary, fallback) = apple.parametric_eq_urls().expect("urls");
        assert!(primary.ends_with(
            "/rtings/in-ear/Apple%20AirPods%20Pro%202%20%2856dB%20%2B%20ANC%29/Apple%20AirPods%20Pro%202%20%2856dB%20%2B%20ANC%29%20ParametricEQ.txt"
        ));
        assert!(fallback.unwrap().ends_with("/ParametricEQ.txt"));

        let hd = entries
            .iter()
            .find(|e| e.name == "Sennheiser HD 600")
            .expect("hd600");
        assert_eq!(hd.profile_name(), "Sennheiser HD 600 (oratory1990)");
    }

    #[test]
    fn search_ranks_exact_and_multi_token_matches_cleanly() {
        let entries = vec![
            AutoEqCatalogEntry::new(
                "Sennheiser HD 600 (balanced earpads)".into(),
                "crinacle".into(),
                "crinacle/over-ear/Sennheiser HD 600 (balanced earpads)".into(),
            ),
            AutoEqCatalogEntry::new(
                "Sennheiser HD 600".into(),
                "oratory1990".into(),
                "oratory1990/over-ear/Sennheiser HD 600".into(),
            ),
            AutoEqCatalogEntry::new(
                "Sennheiser HD 650".into(),
                "oratory1990".into(),
                "oratory1990/over-ear/Sennheiser HD 650".into(),
            ),
        ];

        let exact = search_autoeq_entries(&entries, "sennheiser hd 600", 10);
        assert_eq!(exact.len(), 2);
        assert_eq!(exact[0].name, "Sennheiser HD 600");

        let by_source = search_autoeq_entries(&entries, "600 oratory", 10);
        assert_eq!(by_source.len(), 1);
        assert_eq!(by_source[0].source, "oratory1990");

        assert_eq!(search_autoeq_entries(&entries, "", 2).len(), 2);
    }

    #[test]
    fn cache_roundtrip_preserves_etag_and_rebuilds_search_keys() {
        let path = std::env::temp_dir().join(format!(
            "opvs_autoeq_cache_test_{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache = AutoEqCatalogCache {
            format_version: AUTOEQ_CACHE_FORMAT_VERSION,
            etag: Some("\"abc123\"".into()),
            updated_at_unix: 1_760_000_000,
            entries: vec![AutoEqCatalogEntry::new(
                "Koss KSC75".into(),
                "oratory1990".into(),
                "oratory1990/on-ear/Koss KSC75".into(),
            )],
        };
        cache.save_atomic(&path).expect("save cache");

        let loaded = AutoEqCatalogCache::load_or_default(&path);
        assert_eq!(loaded.etag.as_deref(), Some("\"abc123\""));
        assert_eq!(search_autoeq_entries(&loaded.entries, "ksc75", 5).len(), 1);

        let _ = fs::remove_file(&path);
    }
}
