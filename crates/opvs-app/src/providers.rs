use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use mod_library::indexer::path_key;
use mod_library::{IndexedFile, LibraryEntry, LibraryStore};
use mod_web::WebStore;
use opvs_core::{
    MediaAction, MediaItem, MediaKind, MediaProvider, MediaProviderRegistry, ProviderFuture,
    ProviderInfo, SearchCancel, SearchRequest,
};

use crate::web_bridge::{self, UrlRoute};
use crate::{has_ext, AUDIO_EXTS};

pub(crate) fn register_builtin_providers(
    registry: &MediaProviderRegistry,
    library: LibraryStore,
    web: WebStore,
) {
    registry.register(Arc::new(LocalLibraryProvider { store: library }));
    registry.register(Arc::new(WebSearchProvider { store: web }));
}

/// Простая URL-кодировка компонента запроса (UTF-8, без лишних зависимостей).
pub(crate) fn encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

fn score_text_tokens(title_low: &str, aux_low: &str, tokens: &[String]) -> Option<u32> {
    if tokens.is_empty() {
        return Some(1000);
    }
    let mut total: u32 = 0;
    for tok in tokens {
        if title_low == tok {
            total = total.saturating_add(10_000);
        } else if title_low.starts_with(tok.as_str()) {
            total = total.saturating_add(7_000);
        } else if title_low.contains(tok.as_str()) {
            total = total.saturating_add(4_500);
        } else if aux_low.contains(tok.as_str()) {
            total = total.saturating_add(2_000);
        } else {
            return None;
        }
    }
    Some(total)
}

fn indexed_file_to_item(file: &IndexedFile, in_queue: bool, score: u32) -> MediaItem {
    let base_sub = file.display_subtitle();
    let subtitle = if in_queue && !base_sub.is_empty() {
        format!("Очередь • {base_sub}")
    } else if in_queue {
        "Очередь".to_string()
    } else {
        base_sub
    };

    MediaItem {
        id: file.path.clone(),
        provider_id: "local".into(),
        title: file.title.clone(),
        subtitle,
        duration_sec: if file.duration_sec > 0.0 {
            Some(file.duration_sec)
        } else {
            None
        },
        badge: file.ext.clone(),
        thumbnail_url: None,
        kind: if file.is_audio {
            MediaKind::Audio
        } else {
            MediaKind::Video
        },
        action: MediaAction::PlayNative {
            uri: file.path.clone(),
        },
        score,
    }
}

fn library_entry_to_item(e: &LibraryEntry, in_queue: bool, score: u32) -> MediaItem {
    let p = Path::new(&e.path);
    let is_audio = has_ext(p, AUDIO_EXTS);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| if is_audio { "AUD".into() } else { "VID".into() });
    let title = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| e.title.clone());
    let folder = p
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let subtitle = if in_queue && !folder.is_empty() {
        format!("Очередь • {folder}")
    } else if in_queue {
        "Очередь".to_string()
    } else {
        folder
    };

    MediaItem {
        id: e.path.clone(),
        provider_id: "local".into(),
        title,
        subtitle,
        duration_sec: if e.duration > 0.0 {
            Some(e.duration)
        } else {
            None
        },
        badge: ext,
        thumbnail_url: None,
        kind: if is_audio {
            MediaKind::Audio
        } else {
            MediaKind::Video
        },
        action: MediaAction::PlayNative {
            uri: e.path.clone(),
        },
        score,
    }
}

struct LocalLibraryProvider {
    store: LibraryStore,
}

impl MediaProvider for LocalLibraryProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "local".into(),
            name_ru: "Локально".into(),
            name_en: "Local".into(),
            icon_id: "folder".into(),
            prefix: "loc:".into(),
            placeholder_ru: "Мгновенный поиск по SSD, библиотеке и очереди...".into(),
            placeholder_en: "Instant fuzzy search across SSD folders & queue...".into(),
            supports_search: true,
            supports_home_feed: true,
            is_local: true,
            explicit_only: false,
            priority: 10,
        }
    }

    fn is_enabled(&self) -> bool {
        self.store.is_active()
    }

    fn search<'a>(&'a self, req: SearchRequest) -> ProviderFuture<'a, Vec<MediaItem>> {
        let store = self.store.clone();
        Box::pin(async move {
            if req.cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            let (enabled, queue, history) = store.snapshot();
            if !enabled {
                return Ok(Vec::new());
            }

            let queue_keys: HashSet<String> = queue.iter().map(|e| path_key(&e.path)).collect();
            let history_keys: HashSet<String> = history.iter().map(|e| path_key(&e.path)).collect();

            // 1. Быстрый fuzzy-поиск по всему локальному индексу (nucleo-matcher, <1 мс)
            let mut by_key: HashMap<String, MediaItem> = HashMap::new();
            for (file, mut score) in store.indexer().search(&req.query, req.limit, &req.cancel) {
                let key = path_key(&file.path);
                let in_q = queue_keys.contains(&key);
                if in_q {
                    score = score.saturating_add(400);
                } else if history_keys.contains(&key) {
                    score = score.saturating_add(150);
                }
                by_key.insert(key, indexed_file_to_item(&file, in_q, score));
            }

            if req.cancel.is_cancelled() {
                return Ok(Vec::new());
            }

            // 2. Подмешиваем файлы из очереди/истории, лежащие вне проиндексированных папок
            let tokens: Vec<String> = req
                .query
                .split_whitespace()
                .map(|w| w.to_lowercase())
                .filter(|w| !w.is_empty())
                .collect();

            let combined = queue
                .into_iter()
                .map(|e| (e, true))
                .chain(history.into_iter().map(|e| (e, false)));

            for (entry, in_queue) in combined {
                if req.cancel.is_cancelled() {
                    return Ok(Vec::new());
                }
                let key = path_key(&entry.path);
                if by_key.contains_key(&key) {
                    continue;
                }
                let stem_low = Path::new(&entry.path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_else(|| entry.title.to_lowercase());
                let path_low = entry.path.to_lowercase();
                if let Some(mut score) = score_text_tokens(&stem_low, &path_low, &tokens) {
                    if in_queue {
                        score = score.saturating_add(400);
                    }
                    by_key.insert(key, library_entry_to_item(&entry, in_queue, score));
                }
            }

            let mut items: Vec<MediaItem> = by_key.into_values().collect();
            items.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            });
            items.truncate(req.limit);
            Ok(items)
        })
    }

    fn home_feed<'a>(
        &'a self,
        limit: usize,
        cancel: SearchCancel,
    ) -> ProviderFuture<'a, Vec<MediaItem>> {
        let store = self.store.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            let (enabled, queue, history) = store.snapshot();
            if !enabled {
                return Ok(Vec::new());
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for (idx, (e, in_q)) in queue
                .into_iter()
                .map(|e| (e, true))
                .chain(history.into_iter().map(|e| (e, false)))
                .enumerate()
            {
                if out.len() >= limit {
                    break;
                }
                if seen.insert(path_key(&e.path)) {
                    let score = 5_000u32.saturating_sub(idx as u32);
                    out.push(library_entry_to_item(&e, in_q, score));
                }
            }
            if out.len() < limit {
                let rem = limit - out.len();
                for (file, score) in
                    store
                        .indexer()
                        .query_filtered("", None, rem + out.len(), &cancel)
                {
                    if out.len() >= limit {
                        break;
                    }
                    if seen.insert(path_key(&file.path)) {
                        out.push(indexed_file_to_item(&file, false, score));
                    }
                }
            }
            Ok(out)
        })
    }
}

struct WebSearchProvider {
    store: WebStore,
}

impl MediaProvider for WebSearchProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "web".into(),
            name_ru: "Веб".into(),
            name_en: "Web".into(),
            icon_id: "globe".into(),
            prefix: "web:".into(),
            placeholder_ru: "URL сайта или поиск (YouTube, Twitch, Spotify, Netflix)...".into(),
            placeholder_en: "Site URL or search (YouTube, Twitch, Spotify, Netflix)...".into(),
            supports_search: true,
            supports_home_feed: true,
            is_local: false,
            explicit_only: false,
            priority: 20,
        }
    }

    fn is_enabled(&self) -> bool {
        self.store.is_active()
    }

    fn search<'a>(&'a self, req: SearchRequest) -> ProviderFuture<'a, Vec<MediaItem>> {
        let store = self.store.clone();
        Box::pin(async move {
            if req.cancel.is_cancelled() || !store.is_active() {
                return Ok(Vec::new());
            }

            let trimmed = req.query.trim();
            let mut out = Vec::new();

            match web_bridge::classify_url(trimmed) {
                Some(UrlRoute::DirectMedia(url)) => {
                    let host = web_bridge::display_host(&url);
                    out.push(MediaItem {
                        id: format!("stream:{url}"),
                        provider_id: "web".into(),
                        title: format!("Прямой поток ({host})"),
                        subtitle: url.clone(),
                        duration_sec: None,
                        badge: "STREAM".into(),
                        thumbnail_url: None,
                        kind: MediaKind::Stream,
                        action: MediaAction::PlayNative { uri: url },
                        score: 95_000,
                    });
                }
                Some(UrlRoute::WebSite(url)) => {
                    let host = web_bridge::display_host(&url);
                    out.push(MediaItem {
                        id: format!("url:{url}"),
                        provider_id: "web".into(),
                        title: host,
                        subtitle: url.clone(),
                        duration_sec: None,
                        badge: "WEB".into(),
                        thumbnail_url: None,
                        kind: MediaKind::WebPage,
                        action: MediaAction::OpenWeb { url },
                        score: 90_000,
                    });
                }
                None => {}
            }

            let snap = store.snapshot();
            let mut active_app_name: Option<String> = None;
            if let Some(app) = snap.webapp {
                let name = app.display_name().to_string();
                let url = app.search_url(trimmed);
                active_app_name = Some(name.clone());
                out.push(MediaItem {
                    id: format!("webapp-active:{url}"),
                    provider_id: "web".into(),
                    title: format!("Искать «{trimmed}» в {name}"),
                    subtitle: "Активное веб-приложение".into(),
                    duration_sec: None,
                    badge: "APP".into(),
                    thumbnail_url: None,
                    kind: MediaKind::WebApp,
                    action: MediaAction::OpenWeb { url },
                    score: 85_000,
                });
            }

            let enc = encode_query_component(trimmed);
            let quick_targets = [
                (
                    "YouTube",
                    format!("https://www.youtube.com/results?search_query={enc}"),
                    "Найти на YouTube (uBlock активен)",
                    "YT",
                    MediaKind::WebPage,
                    2_000u32,
                ),
                (
                    "Twitch",
                    format!("https://www.twitch.tv/search?term={enc}"),
                    "Найти стримы и VOD на Twitch",
                    "LIVE",
                    MediaKind::WebPage,
                    1_600u32,
                ),
                (
                    "Spotify Web",
                    format!("https://open.spotify.com/search/{enc}"),
                    "Открыть поиск во встроенном WebView",
                    "DRM",
                    MediaKind::WebApp,
                    1_200u32,
                ),
                (
                    "YouTube Music",
                    format!("https://music.youtube.com/search?q={enc}"),
                    "Открыть поиск во встроенном WebView",
                    "MUSIC",
                    MediaKind::WebApp,
                    1_100u32,
                ),
                (
                    "SoundCloud",
                    format!("https://soundcloud.com/search?q={enc}"),
                    "Открыть поиск во встроенном WebView",
                    "AUDIO",
                    MediaKind::WebApp,
                    1_000u32,
                ),
            ];

            for (name, url, subtitle, badge, kind, score) in quick_targets {
                if active_app_name.as_deref() == Some(name) {
                    continue;
                }
                out.push(MediaItem {
                    id: format!("webquick:{name}:{enc}"),
                    provider_id: "web".into(),
                    title: format!("{name}: {trimmed}"),
                    subtitle: subtitle.into(),
                    duration_sec: None,
                    badge: badge.into(),
                    thumbnail_url: None,
                    kind,
                    action: MediaAction::OpenWeb { url },
                    score,
                });
            }

            out.truncate(req.limit);
            Ok(out)
        })
    }

    fn home_feed<'a>(
        &'a self,
        limit: usize,
        cancel: SearchCancel,
    ) -> ProviderFuture<'a, Vec<MediaItem>> {
        let store = self.store.clone();
        Box::pin(async move {
            if cancel.is_cancelled() || !store.is_active() {
                return Ok(Vec::new());
            }
            let sites = [
                (
                    "YouTube",
                    "https://www.youtube.com/",
                    "Видео без рекламы (uBlock + Sync)",
                    "YT",
                    MediaKind::WebPage,
                ),
                (
                    "Twitch",
                    "https://www.twitch.tv/",
                    "Стримы и VOD (uBlock + Sync)",
                    "LIVE",
                    MediaKind::WebPage,
                ),
                (
                    "Netflix",
                    "https://www.netflix.com/",
                    "Кинотеатр (Widevine DRM)",
                    "DRM",
                    MediaKind::WebPage,
                ),
                (
                    "Spotify Web",
                    "https://open.spotify.com/",
                    "Музыкальное Web-App (DRM + AdBlock)",
                    "DRM",
                    MediaKind::WebApp,
                ),
                (
                    "YouTube Music",
                    "https://music.youtube.com/",
                    "Музыкальное Web-App (AdBlock)",
                    "MUSIC",
                    MediaKind::WebApp,
                ),
                (
                    "SoundCloud",
                    "https://soundcloud.com/",
                    "Музыкальное Web-App (AdBlock)",
                    "AUDIO",
                    MediaKind::WebApp,
                ),
            ];
            let out = sites
                .into_iter()
                .take(limit)
                .enumerate()
                .map(|(idx, (name, url, subtitle, badge, kind))| MediaItem {
                    id: format!("home:{url}"),
                    provider_id: "web".into(),
                    title: name.into(),
                    subtitle: subtitle.into(),
                    duration_sec: None,
                    badge: badge.into(),
                    thumbnail_url: None,
                    kind,
                    action: MediaAction::OpenWeb { url: url.into() },
                    score: 3_000u32.saturating_sub(idx as u32),
                })
                .collect();
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encoding_handles_spaces_and_cyrillic() {
        assert_eq!(encode_query_component("Sample Track"), "Sample%20Track");
        assert_eq!(
            encode_query_component("тест и мир"),
            "%D1%82%D0%B5%D1%81%D1%82%20%D0%B8%20%D0%BC%D0%B8%D1%80"
        );
    }

    #[test]
    fn token_scoring_prefers_exact_and_prefix_matches() {
        let exact = score_text_tokens("alpha", "c:/media/alpha.flac", &["alpha".into()]).unwrap();
        let prefix = score_text_tokens(
            "alpha remix",
            "c:/media/alpha remix.flac",
            &["alpha".into()],
        )
        .unwrap();
        let contains = score_text_tokens(
            "my alpha ost",
            "c:/media/my alpha ost.flac",
            &["alpha".into()],
        )
        .unwrap();
        let path_only =
            score_text_tokens("track01", "c:/media/alpha/track01.flac", &["alpha".into()]).unwrap();
        assert!(exact > prefix);
        assert!(prefix > contains);
        assert!(contains > path_only);
        assert_eq!(
            score_text_tokens("track01", "c:/media/other/track01.flac", &["alpha".into()]),
            None
        );
    }
}
