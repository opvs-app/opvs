pub mod cdp;
pub mod proxy;
pub mod resources;
pub mod transpiler;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::info;

const MAX_TRANSFORM_HTML_BYTES: usize = 8 * 1024 * 1024;
const MAX_TRANSFORM_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_TRANSFORM_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// 1x1 прозрачный GIF для безопасной подмены рекламных пикселей и баннеров.
const TRANSPARENT_GIF_1X1: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xFF, 0xFF, 0xFF, 0x21, 0xF9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B,
];

const NOOP_JS: &[u8] = b"/* opvs-shield noop */\n";
const NOOP_CSS: &[u8] = b"/* opvs-shield noop */\n";
const NOOP_JSON: &[u8] = b"{}";
const NOOP_HTML: &[u8] = b"<!DOCTYPE html><html><body></body></html>";
const NOOP_VAST_XML: &[u8] = b"<VAST version=\"3.0\"/>";

/// Настоящий валидный пустой MP4-контейнер (`noop-1s.mp4`).
/// В Chromium корректно декодируется и в `<audio>`, и в `<video>`,
/// мгновенно завершая рекламный слот без `MEDIA_ERR_SRC_NOT_SUPPORTED` и зависаний в `0:00`.
const NOOP_1S_MP4: &[u8] = include_bytes!("noop-1s.mp4");

pub fn noop_1s_mp4_data_uri() -> &'static str {
    static DATA_URI: OnceLock<String> = OnceLock::new();
    DATA_URI
        .get_or_init(|| format!("data:video/mp4;base64,{}", B64.encode(NOOP_1S_MP4)))
        .as_str()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoopKind {
    Script,
    Json,
    Css,
    ImageGif,
    MediaMp4,
    EmptyHtml,
    VastXml,
    Empty204,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoopResponse {
    pub status: i32,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub body: &'static [u8],
}

impl NoopKind {
    pub fn response(self) -> NoopResponse {
        match self {
            Self::Script => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "application/javascript; charset=utf-8",
                body: NOOP_JS,
            },
            Self::Json => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "application/json; charset=utf-8",
                body: NOOP_JSON,
            },
            Self::Css => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "text/css; charset=utf-8",
                body: NOOP_CSS,
            },
            Self::ImageGif => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "image/gif",
                body: TRANSPARENT_GIF_1X1,
            },
            Self::MediaMp4 => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "video/mp4",
                body: NOOP_1S_MP4,
            },
            Self::EmptyHtml => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "text/html; charset=utf-8",
                body: NOOP_HTML,
            },
            Self::VastXml => NoopResponse {
                status: 200,
                reason: "OK",
                content_type: "application/xml; charset=utf-8",
                body: NOOP_VAST_XML,
            },
            Self::Empty204 => NoopResponse {
                status: 204,
                reason: "No Content",
                content_type: "text/plain; charset=utf-8",
                body: b"",
            },
        }
    }
}

/// Подбирает безопасный `200 OK` / `204` Noop-ответ по типу ресурса и URL,
/// чтобы сайты и плееры не падали в ошибку хендшейка как от голого `403`.
pub fn infer_noop_kind(url: &str, resource_type: &str) -> NoopKind {
    let low_url = url.to_ascii_lowercase();
    let path = low_url.split(['?', '#']).next().unwrap_or(&low_url);

    if path.contains("vast") || path.contains("vmap") || path.ends_with(".xml") {
        return NoopKind::VastXml;
    }

    let is_media_ext = path.ends_with(".mp4")
        || path.ends_with(".m4v")
        || path.ends_with(".webm")
        || path.ends_with(".mov")
        || path.ends_with(".mp3")
        || path.ends_with(".m4a")
        || path.ends_with(".ogg")
        || path.ends_with(".aac");

    match resource_type {
        "script" => NoopKind::Script,
        "stylesheet" => NoopKind::Css,
        "image" => NoopKind::ImageGif,
        "media" => NoopKind::MediaMp4,
        "subdocument" => NoopKind::EmptyHtml,
        "xmlhttprequest" | "fetch" => {
            if is_media_ext
                || (low_url.contains("adstudio-assets.scdn.co") && !path.ends_with(".json"))
            {
                NoopKind::MediaMp4
            } else if path.ends_with(".js") || path.ends_with(".mjs") {
                NoopKind::Script
            } else if path.ends_with(".css") {
                NoopKind::Css
            } else if path.ends_with(".html") || path.ends_with(".htm") {
                NoopKind::EmptyHtml
            } else {
                NoopKind::Json
            }
        }
        _ => {
            if is_media_ext || low_url.contains("adstudio-assets.scdn.co") {
                NoopKind::MediaMp4
            } else if path.ends_with(".js") || path.ends_with(".mjs") {
                NoopKind::Script
            } else if path.ends_with(".json") {
                NoopKind::Json
            } else if path.ends_with(".css") {
                NoopKind::Css
            } else if path.ends_with(".html") || path.ends_with(".htm") {
                NoopKind::EmptyHtml
            } else if path.ends_with(".png")
                || path.ends_with(".jpg")
                || path.ends_with(".jpeg")
                || path.ends_with(".gif")
                || path.ends_with(".webp")
            {
                NoopKind::ImageGif
            } else {
                NoopKind::Empty204
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ShieldTelemetry {
    pub noop_replaced: u64,
    #[serde(default)]
    pub redirects_served: u64,
    #[serde(default)]
    pub scriptlets_injected: u64,
    #[serde(default)]
    pub csp_injected: u64,
    #[serde(default)]
    pub params_stripped: u64,
    #[serde(default)]
    pub body_replaced: u64,
    #[serde(default)]
    pub html_filtered: u64,
    pub cdp_patched: u64,
    pub yt_ads_pruned: u64,
    pub spotify_ads_skipped: u64,
    pub hls_vast_stripped: u64,
}

#[derive(Default)]
struct ShieldCountersInner {
    noop_replaced: AtomicU64,
    redirects_served: AtomicU64,
    scriptlets_injected: AtomicU64,
    csp_injected: AtomicU64,
    params_stripped: AtomicU64,
    body_replaced: AtomicU64,
    html_filtered: AtomicU64,
    cdp_patched: AtomicU64,
    yt_ads_pruned: AtomicU64,
    spotify_ads_skipped: AtomicU64,
    hls_vast_stripped: AtomicU64,
}

#[derive(Clone, Default)]
pub struct ShieldCounters {
    inner: Arc<ShieldCountersInner>,
}

impl ShieldCounters {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_noop(&self) {
        self.inner.noop_replaced.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_redirect(&self) {
        self.inner.redirects_served.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_scriptlet_injected(&self) {
        self.inner
            .scriptlets_injected
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_csp_injected(&self) {
        self.inner.csp_injected.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_params_stripped(&self, count: usize) {
        self.inner
            .params_stripped
            .fetch_add(count.max(1) as u64, Ordering::Relaxed);
    }

    pub fn record_body_replaced(&self, count: usize) {
        self.inner
            .body_replaced
            .fetch_add(count.max(1) as u64, Ordering::Relaxed);
    }

    pub fn record_html_filtered(&self, count: usize) {
        self.inner
            .html_filtered
            .fetch_add(count.max(1) as u64, Ordering::Relaxed);
    }

    pub fn record_yt_pruned(&self, fields: usize) {
        self.inner.cdp_patched.fetch_add(1, Ordering::Relaxed);
        self.inner
            .yt_ads_pruned
            .fetch_add(fields.max(1) as u64, Ordering::Relaxed);
    }

    pub fn record_spotify_skipped(&self, count: usize) {
        self.inner.cdp_patched.fetch_add(1, Ordering::Relaxed);
        self.inner
            .spotify_ads_skipped
            .fetch_add(count.max(1) as u64, Ordering::Relaxed);
    }

    pub fn record_hls_vast_stripped(&self, count: usize) {
        self.inner.cdp_patched.fetch_add(1, Ordering::Relaxed);
        self.inner
            .hls_vast_stripped
            .fetch_add(count.max(1) as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> ShieldTelemetry {
        ShieldTelemetry {
            noop_replaced: self.inner.noop_replaced.load(Ordering::Relaxed),
            redirects_served: self.inner.redirects_served.load(Ordering::Relaxed),
            scriptlets_injected: self.inner.scriptlets_injected.load(Ordering::Relaxed),
            csp_injected: self.inner.csp_injected.load(Ordering::Relaxed),
            params_stripped: self.inner.params_stripped.load(Ordering::Relaxed),
            body_replaced: self.inner.body_replaced.load(Ordering::Relaxed),
            html_filtered: self.inner.html_filtered.load(Ordering::Relaxed),
            cdp_patched: self.inner.cdp_patched.load(Ordering::Relaxed),
            yt_ads_pruned: self.inner.yt_ads_pruned.load(Ordering::Relaxed),
            spotify_ads_skipped: self.inner.spotify_ads_skipped.load(Ordering::Relaxed),
            hls_vast_stripped: self.inner.hls_vast_stripped.load(Ordering::Relaxed),
        }
    }
}

/// Целевой тип ответа для CDP Response Surgeon (`Fetch.enable` на стадии `Response`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdpTarget {
    YouTubePlayerApi,
    YouTubePageHtml,
    SpotifyStateApi,
    SpotifyStorageResolveAd,
    HlsManifest,
    VastXml,
}

/// Точные URL-паттерны для CDP `Fetch.enable`: перехватываем только целевые API/манифесты,
/// не тормозя 99.9% обычного трафика (видеочанки, DRM, картинки, шрифты).
pub const CDP_FETCH_URL_PATTERNS: &[&str] = &[
    "*://*.youtube.com/youtubei/v1/player*",
    "*://*.youtube.com/youtubei/v1/get_watch*",
    "*://*.youtube.com/youtubei/v1/next*",
    "*://*.youtube.com/youtubei/v1/browse*",
    "*://*.youtube.com/youtubei/v1/search*",
    "*://*.youtube.com/youtubei/v1/reel/*",
    "*://*.youtube.com/watch*",
    "*://*.youtube.com/",
    "*://*.youtube.com/?*",
    "*://*.spotify.com/track-playback/*",
    "*://*.spotify.com/connect-state/*",
    "*://*.spotify.com/storage-resolve/files/audio/interactive*",
    "*://*/*.m3u8*",
    "*://*vast*",
    "*://*vmap*",
];

pub fn classify_cdp_target(url: &str) -> Option<CdpTarget> {
    let low = url.to_ascii_lowercase();
    let (no_query, query) = low
        .split_once('?')
        .map(|(p, q)| (p, q.split('#').next().unwrap_or("")))
        .unwrap_or((low.split('#').next().unwrap_or(&low), ""));

    if no_query.contains("youtube.com/youtubei/v1/player")
        || no_query.contains("youtube.com/youtubei/v1/get_watch")
        || no_query.contains("youtube.com/youtubei/v1/next")
        || no_query.contains("youtube.com/youtubei/v1/browse")
        || no_query.contains("youtube.com/youtubei/v1/search")
        || no_query.contains("youtube.com/youtubei/v1/reel/")
    {
        return Some(CdpTarget::YouTubePlayerApi);
    }
    if no_query.contains("youtube.com/watch") {
        if query.contains("pbj=1") {
            return Some(CdpTarget::YouTubePlayerApi);
        }
        return Some(CdpTarget::YouTubePageHtml);
    }
    if no_query.ends_with("youtube.com") || no_query.ends_with("youtube.com/") {
        return Some(CdpTarget::YouTubePageHtml);
    }
    if no_query.contains("spotify.com/") {
        if no_query.contains("/track-playback/") || no_query.contains("/connect-state/") {
            return Some(CdpTarget::SpotifyStateApi);
        }
        // Реальные треки идут через `/storage-resolve/v2/files/audio/interactive/...`,
        // а реклама — через `/storage-resolve/files/audio/interactive/...` (без `/v2/`).
        if no_query.contains("/storage-resolve/files/audio/interactive")
            && !no_query.contains("/storage-resolve/v2/")
        {
            return Some(CdpTarget::SpotifyStorageResolveAd);
        }
        return None;
    }
    if no_query.ends_with(".m3u8") || low.contains(".m3u8?") {
        return Some(CdpTarget::HlsManifest);
    }
    if no_query.contains("vast") || no_query.contains("vmap") {
        return Some(CdpTarget::VastXml);
    }
    None
}

/// Проверяет по URL, HTTP-методу, статусу и `Content-Type`, нужно ли прогонять тело ответа
/// через Response Surgeon (YouTube / Spotify / HLS / VAST).
/// Используется и в `opvs-shield-proxy`, и в фолбэк-слое CDP.
pub fn should_inspect_surgeon_target(
    url: &str,
    method: &str,
    status_code: u16,
    content_type: Option<&str>,
) -> Option<CdpTarget> {
    if status_code != 200 {
        return None;
    }
    if method.eq_ignore_ascii_case("OPTIONS") || method.eq_ignore_ascii_case("HEAD") {
        return None;
    }
    let target = classify_cdp_target(url)?;

    if let Some(ct_raw) = content_type {
        let ct = ct_raw.to_ascii_lowercase();
        let ok = match target {
            CdpTarget::YouTubePageHtml => ct.contains("text/html"),
            CdpTarget::YouTubePlayerApi => {
                ct.contains("json")
                    || ct.contains("javascript")
                    || ct.contains("text/plain")
                    || ct.contains("multipart")
            }
            CdpTarget::SpotifyStateApi | CdpTarget::SpotifyStorageResolveAd => {
                ct.contains("json") || ct.contains("javascript") || ct.contains("text/plain")
            }
            CdpTarget::HlsManifest => {
                ct.contains("mpegurl")
                    || ct.contains("text/")
                    || ct.contains("octet-stream")
                    || ct.contains("vnd.apple")
            }
            CdpTarget::VastXml => ct.contains("xml") || ct.contains("text/") || ct.contains("json"),
        };
        if !ok {
            return None;
        }
    }

    Some(target)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformOutcome {
    pub body: String,
    pub target: CdpTarget,
    pub removed_count: usize,
    pub content_type_override: Option<&'static str>,
}

/// Единая точка трансформации HTTP-ответов для CDP Response Surgeon.
/// Возвращает `Some(...)` только если тело ответа реально было изменено.
pub fn transform_response(
    url: &str,
    body: &str,
    counters: Option<&ShieldCounters>,
) -> Option<TransformOutcome> {
    let target = classify_cdp_target(url)?;
    match target {
        CdpTarget::YouTubePlayerApi => {
            let (patched, removed) = prune_youtube_payload(body)?;
            if let Some(c) = counters {
                c.record_yt_pruned(removed);
            }
            Some(TransformOutcome {
                body: patched,
                target,
                removed_count: removed,
                content_type_override: None,
            })
        }
        CdpTarget::YouTubePageHtml => {
            let (patched, removed) = prune_youtube_page_html(body)?;
            if let Some(c) = counters {
                c.record_yt_pruned(removed);
            }
            Some(TransformOutcome {
                body: patched,
                target,
                removed_count: removed,
                content_type_override: None,
            })
        }
        CdpTarget::SpotifyStateApi => {
            let (patched, skipped) = patch_spotify_state_json(body)?;
            if let Some(c) = counters {
                c.record_spotify_skipped(skipped);
            }
            Some(TransformOutcome {
                body: patched,
                target,
                removed_count: skipped,
                content_type_override: None,
            })
        }
        CdpTarget::SpotifyStorageResolveAd => {
            let (patched, count) = patch_spotify_storage_resolve_json(body)?;
            if let Some(c) = counters {
                c.record_spotify_skipped(count);
            }
            Some(TransformOutcome {
                body: patched,
                target,
                removed_count: count,
                content_type_override: None,
            })
        }
        CdpTarget::HlsManifest => {
            let (patched, stripped) = strip_hls_ads(body)?;
            if let Some(c) = counters {
                c.record_hls_vast_stripped(stripped);
            }
            Some(TransformOutcome {
                body: patched,
                target,
                removed_count: stripped,
                content_type_override: None,
            })
        }
        CdpTarget::VastXml => {
            let patched = strip_vast_xml(body)?;
            if let Some(c) = counters {
                c.record_hls_vast_stripped(1);
            }
            Some(TransformOutcome {
                body: patched,
                target,
                removed_count: 1,
                content_type_override: Some("application/xml; charset=utf-8"),
            })
        }
    }
}

// =============================================================================
// 1. YouTube Recursive JSON / Multipart / HTML Surgeon (транспортный уровень)
// =============================================================================

const YT_AD_KEYS: &[&str] = &[
    "adPlacements",
    "adSlots",
    "playerAds",
    "bkaEnforcementMessageViewModel",
    "adSlotRenderer",
    "promotedSparklesWebRenderer",
    "promotedSparklesTextSearchRenderer",
    "inFeedAdLayoutRenderer",
    "bannerPromoRenderer",
    "statementBannerRenderer",
];

fn has_yt_ad_marker(body: &str) -> bool {
    YT_AD_KEYS.iter().any(|k| body.contains(k)) || body.contains("adClientParams")
}

fn is_yt_ad_feed_item(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.contains_key("adSlotRenderer")
        || obj.contains_key("promotedSparklesWebRenderer")
        || obj.contains_key("promotedSparklesTextSearchRenderer")
        || obj.contains_key("inFeedAdLayoutRenderer")
        || obj.contains_key("bannerPromoRenderer")
        || obj.contains_key("statementBannerRenderer")
    {
        return true;
    }
    // Карточка главной/поиска: `richItemRenderer.content.adSlotRenderer`
    if let Some(content) = obj
        .get("richItemRenderer")
        .and_then(|v| v.get("content"))
        .and_then(|v| v.as_object())
    {
        if content.contains_key("adSlotRenderer")
            || content.contains_key("promotedSparklesWebRenderer")
            || content.contains_key("inFeedAdLayoutRenderer")
        {
            return true;
        }
    }
    // Баннерная секция на главной: `richSectionRenderer.content.statementBannerRenderer`
    if let Some(content) = obj
        .get("richSectionRenderer")
        .and_then(|v| v.get("content"))
        .and_then(|v| v.as_object())
    {
        if content.contains_key("statementBannerRenderer")
            || content.contains_key("bannerPromoRenderer")
            || content.contains_key("adSlotRenderer")
        {
            return true;
        }
    }
    // Реклама в Shorts (`reelWatchEndpoint.adClientParams`)
    obj.get("command")
        .and_then(|v| v.get("reelWatchEndpoint"))
        .and_then(|v| v.as_object())
        .is_some_and(|ep| ep.contains_key("adClientParams"))
}

fn prune_youtube_value_recursive(val: &mut Value) -> usize {
    match val {
        Value::Object(obj) => {
            let mut removed = 0usize;
            for &key in YT_AD_KEYS {
                if let Some(existing) = obj.get(key) {
                    let non_empty = match existing {
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(m) => !m.is_empty(),
                        Value::String(s) => !s.is_empty(),
                        Value::Null => false,
                        _ => true,
                    };
                    if non_empty {
                        removed += 1;
                    }
                    obj.remove(key);
                }
            }
            for child in obj.values_mut() {
                removed += prune_youtube_value_recursive(child);
            }
            removed
        }
        Value::Array(arr) => {
            let mut removed = 0usize;
            let before = arr.len();
            arr.retain(|item| !is_yt_ad_feed_item(item));
            removed += before.saturating_sub(arr.len());
            for item in arr.iter_mut() {
                removed += prune_youtube_value_recursive(item);
            }
            removed
        }
        _ => 0,
    }
}

fn prune_single_yt_json(raw: &str) -> Option<(String, usize)> {
    let (prefix, json_part) = if let Some(rest) = raw.strip_prefix(")]}'\r\n") {
        (")]}'\r\n", rest)
    } else if let Some(rest) = raw.strip_prefix(")]}'\n") {
        (")]}'\n", rest)
    } else {
        ("", raw)
    };
    let mut val: Value = serde_json::from_str(json_part).ok()?;
    let removed = prune_youtube_value_recursive(&mut val);
    if removed == 0 {
        return None;
    }
    let serialized = serde_json::to_string(&val).ok()?;
    if prefix.is_empty() {
        Some((serialized, removed))
    } else {
        Some((format!("{prefix}{serialized}"), removed))
    }
}

fn update_multipart_part_content_length(header_block: &str, new_len: usize) -> String {
    let line_ending = if header_block.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut changed = false;
    let lines: Vec<String> = header_block
        .split(line_ending)
        .map(|line| {
            if let Some((k, _)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    changed = true;
                    return format!("{k}: {new_len}");
                }
            }
            line.to_string()
        })
        .collect();
    if changed {
        lines.join(line_ending)
    } else {
        header_block.to_string()
    }
}

/// Чистит `multipart/mixed` ответы `/youtubei/v1/get_watch` (формат YouTube SPA 2025–2026),
/// сохраняя границы `--boundary` и пересчитывая `Content-Length` у пропатченных частей.
fn prune_youtube_multipart(body: &str) -> Option<(String, usize)> {
    let first_line = body.lines().next()?.trim();
    if !first_line.starts_with("--") || first_line.len() < 4 {
        return None;
    }
    let boundary = first_line;
    let mut out = String::with_capacity(body.len());
    let mut total_removed = 0usize;
    let mut pos = 0usize;

    while let Some(rel) = body[pos..].find(boundary) {
        let b_start = pos + rel;
        out.push_str(&body[pos..b_start]);
        let after_b = b_start + boundary.len();
        out.push_str(boundary);

        // Конечная граница `--boundary--`
        if body[after_b..].starts_with("--") {
            out.push_str(&body[after_b..]);
            pos = body.len();
            break;
        }

        let next_b = body[after_b..]
            .find(boundary)
            .map(|r| after_b + r)
            .unwrap_or(body.len());
        let part = &body[after_b..next_b];

        let sep = part
            .find("\r\n\r\n")
            .map(|i| (i, 4usize))
            .or_else(|| part.find("\n\n").map(|i| (i, 2usize)));

        if let Some((hdr_end, sep_len)) = sep {
            let hdrs = &part[..hdr_end];
            let payload_raw = &part[hdr_end + sep_len..];
            let (payload_core, trailing_nl) = if let Some(s) = payload_raw.strip_suffix("\r\n") {
                (s, "\r\n")
            } else if let Some(s) = payload_raw.strip_suffix('\n') {
                (s, "\n")
            } else {
                (payload_raw, "")
            };
            let trimmed = payload_core.trim();
            if has_yt_ad_marker(trimmed) && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
                if let Some((patched_json, rem)) = prune_single_yt_json(trimmed) {
                    let updated_hdrs =
                        update_multipart_part_content_length(hdrs, patched_json.len());
                    out.push_str(&updated_hdrs);
                    out.push_str(&part[hdr_end..hdr_end + sep_len]);
                    out.push_str(&patched_json);
                    out.push_str(trailing_nl);
                    total_removed += rem;
                    pos = next_b;
                    continue;
                }
            }
        }

        out.push_str(part);
        pos = next_b;
    }

    if pos < body.len() {
        out.push_str(&body[pos..]);
    }
    if total_removed == 0 {
        None
    } else {
        Some((out, total_removed))
    }
}

/// Универсальная зачистка любого YouTube API ответа:
/// плоский JSON, JSON-массив, XSSI `)]}'`, `multipart/mixed` (`/get_watch`) или NDJSON.
pub fn prune_youtube_payload(body: &str) -> Option<(String, usize)> {
    if body.is_empty() || body.len() > MAX_TRANSFORM_JSON_BYTES || !has_yt_ad_marker(body) {
        return None;
    }

    // 1. Стандартный JSON / JSON-массив / XSSI-префикс
    if let Some(res) = prune_single_yt_json(body) {
        return Some(res);
    }

    // 2. `multipart/mixed` из `/youtubei/v1/get_watch`
    if body.trim_start().starts_with("--") {
        if let Some(res) = prune_youtube_multipart(body) {
            return Some(res);
        }
    }

    // 3. Потоковый NDJSON / несколько JSON-объектов в одном ответе
    let mut out = String::with_capacity(body.len());
    let mut total_removed = 0usize;
    let mut cursor = 0usize;
    let bytes = body.as_bytes();

    while cursor < bytes.len() {
        let Some(rel_brace) = body[cursor..].find('{') else {
            break;
        };
        let obj_start = cursor + rel_brace;
        let Some(obj_end) = find_json_object_end(body, obj_start) else {
            break;
        };
        let slice = &body[obj_start..=obj_end];
        if has_yt_ad_marker(slice) {
            if let Some((patched, rem)) = prune_single_yt_json(slice) {
                out.push_str(&body[cursor..obj_start]);
                out.push_str(&patched);
                total_removed += rem;
                cursor = obj_end + 1;
                continue;
            }
        }
        out.push_str(&body[cursor..=obj_end]);
        cursor = obj_end + 1;
    }

    if total_removed == 0 {
        return None;
    }
    out.push_str(&body[cursor..]);
    Some((out, total_removed))
}

fn find_json_object_end(src: &str, open_brace_idx: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if bytes.get(open_brace_idx) != Some(&b'{') {
        return None;
    }
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate().skip(open_brace_idx) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn escape_json_for_html_script(json: &str) -> String {
    if !json.contains(['<', '\u{2028}', '\u{2029}']) {
        return json.to_string();
    }
    let mut out = String::with_capacity(json.len() + 32);
    for ch in json.chars() {
        match ch {
            '<' => out.push_str(r"\u003c"),
            '\u{2028}' => out.push_str(r"\u2028"),
            '\u{2029}' => out.push_str(r"\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

/// Вырезает рекламные слоты из встроенных `ytInitialPlayerResponse` и `ytInitialData`
/// в HTML-страницах YouTube (`/watch` и Главная).
pub fn prune_youtube_page_html(html: &str) -> Option<(String, usize)> {
    if html.is_empty() || html.len() > MAX_TRANSFORM_HTML_BYTES || !has_yt_ad_marker(html) {
        return None;
    }
    const NEEDLES: &[&str] = &[
        "var ytInitialPlayerResponse =",
        "window[\"ytInitialPlayerResponse\"] =",
        "ytInitialPlayerResponse =",
        "var ytInitialData =",
        "window[\"ytInitialData\"] =",
    ];

    let mut search_from = 0usize;
    let mut out = String::new();
    let mut total_removed = 0usize;

    while let Some((found_rel, needle_len)) = NEEDLES
        .iter()
        .filter_map(|n| html[search_from..].find(n).map(|pos| (pos, n.len())))
        .min_by_key(|(pos, _)| *pos)
    {
        let abs_after_eq = search_from + found_rel + needle_len;
        let rest = &html[abs_after_eq..];
        let ws_len = rest.len() - rest.trim_start().len();
        let json_start = abs_after_eq + ws_len;

        if html.as_bytes().get(json_start) != Some(&b'{') {
            if total_removed > 0 {
                out.push_str(&html[search_from..abs_after_eq]);
            }
            search_from = abs_after_eq;
            continue;
        }

        let Some(json_end) = find_json_object_end(html, json_start) else {
            break;
        };
        let slice = &html[json_start..=json_end];
        if has_yt_ad_marker(slice) {
            if let Some((patched_json, removed)) = prune_single_yt_json(slice) {
                if total_removed == 0 {
                    out.reserve(html.len());
                    out.push_str(&html[..json_start]);
                } else {
                    out.push_str(&html[search_from..json_start]);
                }
                out.push_str(&escape_json_for_html_script(&patched_json));
                total_removed += removed;
                search_from = json_end + 1;
                continue;
            }
        }
        if total_removed > 0 {
            out.push_str(&html[search_from..=json_end]);
        }
        search_from = json_end + 1;
    }

    if total_removed == 0 {
        return None;
    }
    out.push_str(&html[search_from..]);
    Some((out, total_removed))
}

// =============================================================================
// 2. Spotify Surgeon (`state_machine` + `/storage-resolve/files/audio/interactive`)
// =============================================================================

/// Подменяет `cdnurl` в ответе `/storage-resolve/files/audio/interactive/...` (рекламный слот)
/// на inline `data:video/mp4;base64,...` (валидный `noop-1s.mp4`), как в uBlock Origin.
pub fn patch_spotify_storage_resolve_json(body: &str) -> Option<(String, usize)> {
    if body.is_empty() || body.len() > MAX_TRANSFORM_JSON_BYTES || !body.contains("cdnurl") {
        return None;
    }
    let mut val: Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object_mut()?;
    let cdn_arr = obj.get("cdnurl").and_then(|v| v.as_array())?;
    if cdn_arr.is_empty() {
        return None;
    }
    obj.insert(
        "cdnurl".to_string(),
        Value::Array(vec![Value::String(noop_1s_mp4_data_uri().to_string())]),
    );
    let patched = serde_json::to_string(&val).ok()?;
    Some((patched, 1))
}

fn is_spotify_ad_uri(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.starts_with("spotify:ad:") || low.contains(":ad:")
}

fn is_spotify_ad_track(track: &Value) -> bool {
    let Some(obj) = track.as_object() else {
        return false;
    };

    if obj
        .get("uri")
        .and_then(|v| v.as_str())
        .is_some_and(is_spotify_ad_uri)
    {
        return true;
    }
    if obj
        .get("content_type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ad") || s.eq_ignore_ascii_case("advertisement"))
    {
        return true;
    }
    if obj
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ad") || s.eq_ignore_ascii_case("advertisement"))
    {
        return true;
    }
    if obj
        .get("provider")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ad"))
    {
        return true;
    }

    if let Some(meta) = obj.get("metadata").and_then(|v| v.as_object()) {
        if meta
            .get("uri")
            .and_then(|v| v.as_str())
            .is_some_and(is_spotify_ad_uri)
            || meta
                .get("context_uri")
                .and_then(|v| v.as_str())
                .is_some_and(is_spotify_ad_uri)
        {
            return true;
        }
        if meta
            .get("uri_type")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("ad"))
            || meta
                .get("media_type")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("ad"))
        {
            return true;
        }
        if let Some(is_ad) = meta.get("is_advertisement") {
            if is_ad.as_bool() == Some(true)
                || is_ad
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("true"))
            {
                return true;
            }
        }
        if meta
            .get("advertiser")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }

    false
}

fn is_spotify_ad_state(state: &Value, ad_track_indices: &HashSet<usize>) -> bool {
    let Some(obj) = state.as_object() else {
        return false;
    };
    if let Some(t_idx) = obj.get("track").and_then(|v| v.as_u64()) {
        if ad_track_indices.contains(&(t_idx as usize)) {
            return true;
        }
    }
    if obj
        .get("track_uri")
        .and_then(|v| v.as_str())
        .is_some_and(is_spotify_ad_uri)
    {
        return true;
    }
    if obj
        .get("uri")
        .and_then(|v| v.as_str())
        .is_some_and(is_spotify_ad_uri)
    {
        return true;
    }
    false
}

fn transition_state_index(state: &Value, key: &str) -> Option<usize> {
    state
        .get("transitions")
        .and_then(|t| t.get(key))
        .and_then(|node| node.get("state_index"))
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
}

/// Идёт строго по реальным рёбрам `advance` / `skip_next` от рекламного стейта `start`
/// до первого чистого стейта. Никогда не подставляет случайный соседний индекс из массива.
fn follow_ad_edges_to_clean(states: &[Value], ad_flags: &[bool], start: usize) -> Option<usize> {
    let mut cur = start;
    let mut visited = HashSet::with_capacity(8);

    while cur < states.len() && visited.insert(cur) {
        if !ad_flags[cur] {
            return Some(cur);
        }
        let next = transition_state_index(&states[cur], "advance")
            .or_else(|| transition_state_index(&states[cur], "skip_next"));
        match next {
            Some(idx) if idx < states.len() => cur = idx,
            _ => return None,
        }
    }
    None
}

fn patch_state_machine_object(sm: &mut Value) -> (usize, Option<Vec<Option<usize>>>) {
    let Some(sm_obj) = sm.as_object_mut() else {
        return (0, None);
    };

    let ad_track_indices: HashSet<usize> = sm_obj
        .get("tracks")
        .and_then(|v| v.as_array())
        .map(|tracks| {
            tracks
                .iter()
                .enumerate()
                .filter_map(|(i, tr)| is_spotify_ad_track(tr).then_some(i))
                .collect()
        })
        .unwrap_or_default();

    let Some(states_arr) = sm_obj.get("states").and_then(|v| v.as_array()) else {
        return (0, None);
    };
    if states_arr.is_empty() {
        return (0, None);
    }

    let ad_flags: Vec<bool> = states_arr
        .iter()
        .map(|st| is_spotify_ad_state(st, &ad_track_indices))
        .collect();

    if !ad_flags.iter().any(|&is_ad| is_ad) {
        return (0, None);
    }

    let edge_remap: Vec<Option<usize>> = (0..states_arr.len())
        .map(|i| {
            if ad_flags[i] {
                follow_ad_edges_to_clean(states_arr, &ad_flags, i)
            } else {
                Some(i)
            }
        })
        .collect();

    let graph_diag: String = states_arr
        .iter()
        .enumerate()
        .map(|(i, st)| {
            let tr_str = st
                .get("track")
                .and_then(|v| v.as_u64())
                .map(|t| format!("t{t}"))
                .unwrap_or_else(|| "none".into());
            let adv = transition_state_index(st, "advance");
            let nxt = transition_state_index(st, "skip_next");
            let kind = if ad_flags[i] { "AD" } else { "OK" };
            format!("s{i}[{kind},{tr_str},adv={adv:?},nxt={nxt:?}]")
        })
        .collect::<Vec<_>>()
        .join(" ");

    let mut rewired = 0usize;

    if let Some(states_mut) = sm_obj.get_mut("states").and_then(|v| v.as_array_mut()) {
        for (idx, st) in states_mut.iter_mut().enumerate() {
            if ad_flags[idx] {
                continue;
            }
            let Some(transitions) = st.get_mut("transitions").and_then(|v| v.as_object_mut())
            else {
                continue;
            };

            let clean_skip_next_obj = transitions.get("skip_next").and_then(|obj| {
                let t = obj.get("state_index")?.as_u64()? as usize;
                if t < ad_flags.len() && !ad_flags[t] && t != idx {
                    Some(obj.clone())
                } else {
                    None
                }
            });

            if let Some(adv_target) = transitions
                .get("advance")
                .and_then(|e| e.get("state_index"))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
            {
                if adv_target < ad_flags.len() && ad_flags[adv_target] {
                    if let Some(ref clean_obj) = clean_skip_next_obj {
                        transitions.insert("advance".to_string(), clean_obj.clone());
                        rewired += 1;
                    } else if let Some(clean_idx) = edge_remap[adv_target] {
                        if clean_idx != idx {
                            if let Some(edge) = transitions
                                .get_mut("advance")
                                .and_then(|v| v.as_object_mut())
                            {
                                edge.insert(
                                    "state_index".to_string(),
                                    Value::from(clean_idx as u64),
                                );
                                rewired += 1;
                            }
                        }
                    }
                }
            }

            for edge_key in ["skip_next", "peek_next"] {
                if let Some(edge) = transitions
                    .get_mut(edge_key)
                    .and_then(|v| v.as_object_mut())
                {
                    if let Some(target) = edge.get("state_index").and_then(|v| v.as_u64()) {
                        let t = target as usize;
                        if t < ad_flags.len() && ad_flags[t] {
                            if let Some(clean_idx) = edge_remap[t] {
                                if clean_idx != idx {
                                    edge.insert(
                                        "state_index".to_string(),
                                        Value::from(clean_idx as u64),
                                    );
                                    rewired += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(init_idx) = sm_obj.get("initial_state_index").and_then(|v| v.as_u64()) {
        let i = init_idx as usize;
        if i < ad_flags.len() && ad_flags[i] {
            if let Some(clean) = edge_remap[i] {
                sm_obj.insert("initial_state_index".to_string(), Value::from(clean as u64));
                rewired += 1;
            }
        }
    }

    info!(
        rewired,
        graph = %graph_diag,
        "OPVS Shield inspected Spotify state_machine with ads"
    );

    (rewired, Some(edge_remap))
}

fn patch_spotify_value_recursive(val: &mut Value) -> usize {
    let mut total = 0usize;
    match val {
        Value::Object(map) => {
            if map.contains_key("state_machine") {
                let (rewired, remap_opt) = if let Some(sm) = map.get_mut("state_machine") {
                    patch_state_machine_object(sm)
                } else {
                    (0, None)
                };
                total += rewired;

                if let Some(remap) = remap_opt {
                    if let Some(sref) = map.get_mut("state_ref").and_then(|v| v.as_object_mut()) {
                        if let Some(cur_idx) = sref.get("state_index").and_then(|v| v.as_u64()) {
                            let ci = cur_idx as usize;
                            if let Some(Some(clean)) = remap.get(ci) {
                                if *clean != ci {
                                    sref.insert(
                                        "state_index".to_string(),
                                        Value::from(*clean as u64),
                                    );
                                    total += 1;
                                }
                            }
                        }
                    }
                }
            } else if map.contains_key("states") && map.contains_key("tracks") {
                let mut temp = Value::Object(std::mem::take(map));
                let (rewired, _) = patch_state_machine_object(&mut temp);
                total += rewired;
                if let Value::Object(restored) = temp {
                    *map = restored;
                }
                return total;
            }

            for (k, child) in map.iter_mut() {
                if k == "state_machine" {
                    continue;
                }
                total += patch_spotify_value_recursive(child);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                total += patch_spotify_value_recursive(item);
            }
        }
        _ => {}
    }
    total
}

pub fn patch_spotify_state_json(body: &str) -> Option<(String, usize)> {
    if body.is_empty() || body.len() > MAX_TRANSFORM_JSON_BYTES {
        return None;
    }
    if !body.contains("state_machine") && !body.contains("\"states\"") {
        return None;
    }
    let mut val: Value = serde_json::from_str(body).ok()?;
    let patched = patch_spotify_value_recursive(&mut val);
    if patched == 0 {
        return None;
    }
    let out = serde_json::to_string(&val).ok()?;
    Some((out, patched))
}

// =============================================================================
// 3. HLS / VAST Surgeon (киносайты, аниме-сайты, Twitch SSAI)
// =============================================================================

fn is_hls_ad_daterange(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("twitch-stitched-ad")
        || low.contains("x-tv-twitch-ad")
        || low.contains("scte35-out")
        || low.contains("class=\"ad")
        || low.contains("stitched-ad")
        || low.contains("ad-break")
}

fn is_hls_ad_segment_uri(uri: &str) -> bool {
    let low = uri.to_ascii_lowercase();
    low.contains("doubleclick.net")
        || low.contains("googlesyndication.com")
        || low.contains("imasdk.googleapis.com")
        || low.contains("/stitched-ad")
        || low.contains("/ad-segment")
        || low.contains("/preroll/")
        || low.contains("/midroll/")
        || low.contains("/vast/")
}

fn parse_hls_daterange_duration(line: &str) -> Option<f64> {
    let attrs = line.split_once(':')?.1;
    let mut planned: Option<f64> = None;
    for part in attrs.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"');
        if key.eq_ignore_ascii_case("DURATION") {
            if let Ok(sec) = val.parse::<f64>() {
                if sec.is_finite() && sec > 0.0 && sec <= 600.0 {
                    return Some(sec);
                }
            }
        } else if key.eq_ignore_ascii_case("PLANNED-DURATION") {
            if let Ok(sec) = val.parse::<f64>() {
                if sec.is_finite() && sec > 0.0 && sec <= 600.0 {
                    planned = Some(sec);
                }
            }
        }
    }
    planned
}

fn parse_extinf_duration(trimmed: &str) -> Option<f64> {
    let rest = trimmed.strip_prefix("#EXTINF:")?;
    let num = rest.split(',').next()?.trim();
    let sec = num.parse::<f64>().ok()?;
    (sec.is_finite() && sec > 0.0).then_some(sec)
}

fn has_hls_daterange_closing_marker(remaining_lines: &[&str]) -> bool {
    remaining_lines.iter().any(|l| {
        let t = l.trim();
        t.starts_with("#EXT-X-DISCONTINUITY")
            || t.starts_with("#EXT-X-CUE-IN")
            || (t.starts_with("#EXT-X-DATERANGE") && t.to_ascii_lowercase().contains("scte35-in"))
    })
}

/// Вырезает рекламные SSAI-сегменты (`#EXT-X-CUE-OUT..IN`, `twitch-stitched-ad` и рекламные URI)
/// из HLS-манифеста `.m3u8` до того, как плеер их скачает.
pub fn strip_hls_ads(m3u8: &str) -> Option<(String, usize)> {
    if m3u8.is_empty() || m3u8.len() > MAX_TRANSFORM_TEXT_BYTES || !m3u8.contains("#EXTM3U") {
        return None;
    }

    let lines: Vec<&str> = m3u8.lines().collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut in_cue_out = false;
    let mut in_daterange_ad = false;
    let mut daterange_remaining_sec: Option<f64> = None;
    let mut pending_extinf_sec: Option<f64> = None;
    let mut stripped = 0usize;
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        // Никогда не вырезаем завершающий маркер плейлиста
        if trimmed.starts_with("#EXT-X-ENDLIST") {
            in_cue_out = false;
            in_daterange_ad = false;
            daterange_remaining_sec = None;
            pending_extinf_sec = None;
            out.push(line);
            i += 1;
            continue;
        }

        if trimmed.starts_with("#EXT-X-CUE-OUT") {
            in_cue_out = true;
            stripped += 1;
            i += 1;
            continue;
        }
        if trimmed.starts_with("#EXT-X-CUE-IN") {
            in_cue_out = false;
            in_daterange_ad = false;
            daterange_remaining_sec = None;
            pending_extinf_sec = None;
            i += 1;
            continue;
        }
        if in_cue_out {
            if !trimmed.starts_with('#') && !trimmed.is_empty() {
                stripped += 1;
            }
            i += 1;
            continue;
        }

        if trimmed.starts_with("#EXT-X-DATERANGE") {
            if is_hls_ad_daterange(trimmed) {
                let dur = parse_hls_daterange_duration(trimmed);
                if dur.is_some() || has_hls_daterange_closing_marker(&lines[i + 1..]) {
                    in_daterange_ad = true;
                    daterange_remaining_sec = dur;
                    pending_extinf_sec = None;
                }
                stripped += 1;
                i += 1;
                continue;
            } else if trimmed.to_ascii_lowercase().contains("scte35-in") {
                in_daterange_ad = false;
                daterange_remaining_sec = None;
                pending_extinf_sec = None;
                i += 1;
                continue;
            }
        }
        if trimmed.starts_with("#EXT-X-DISCONTINUITY") && in_daterange_ad {
            in_daterange_ad = false;
            daterange_remaining_sec = None;
            pending_extinf_sec = None;
            i += 1;
            continue;
        }
        if in_daterange_ad {
            if trimmed.starts_with("#EXTINF:") {
                pending_extinf_sec = parse_extinf_duration(trimmed);
                i += 1;
                continue;
            }
            if !trimmed.starts_with('#') && !trimmed.is_empty() {
                stripped += 1;
                if let (Some(rem), Some(seg_dur)) =
                    (daterange_remaining_sec.as_mut(), pending_extinf_sec.take())
                {
                    *rem -= seg_dur;
                    if *rem <= 0.05 {
                        in_daterange_ad = false;
                        daterange_remaining_sec = None;
                    }
                }
            }
            i += 1;
            continue;
        }

        if trimmed.starts_with("#EXTINF:") {
            if let Some(&next_line) = lines.get(i + 1) {
                let next_trimmed = next_line.trim();
                if !next_trimmed.starts_with('#') && is_hls_ad_segment_uri(next_trimmed) {
                    stripped += 1;
                    i += 2;
                    continue;
                }
            }
        }

        out.push(line);
        i += 1;
    }

    if stripped == 0 {
        return None;
    }

    let mut result = out.join("\n");
    if m3u8.ends_with('\n') {
        result.push('\n');
    }
    Some((result, stripped))
}

/// Подменяет непустые VAST/VMAP XML-ответы чистым `<VAST version="3.0"/>`,
/// чтобы видеоплеер киносайта сразу переходил к фильму без ожидания таймаута.
pub fn strip_vast_xml(xml: &str) -> Option<String> {
    if xml.is_empty() || xml.len() > MAX_TRANSFORM_TEXT_BYTES {
        return None;
    }
    let low = xml.to_ascii_lowercase();
    let is_vast = low.contains("<vast") || low.contains("<vmap:vmap") || low.contains("<vmap");
    if !is_vast {
        return None;
    }
    let has_ads = low.contains("<ad ")
        || low.contains("<ad>")
        || low.contains("<adbreak")
        || low.contains("<vmap:adbreak")
        || low.contains("<mediafile");
    if !has_ads {
        return None;
    }
    Some("<VAST version=\"3.0\"/>".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_noop_mp4_is_non_empty_valid_iso_bmff() {
        assert!(
            NOOP_1S_MP4.len() > 256,
            "noop-1s.mp4 слишком маленький: {} байт",
            NOOP_1S_MP4.len()
        );
        assert_eq!(
            &NOOP_1S_MP4[4..8],
            b"ftyp",
            "noop-1s.mp4 должен начинаться с MP4 ftyp"
        );
        assert!(noop_1s_mp4_data_uri().starts_with("data:video/mp4;base64,"));
        assert_eq!(NoopKind::MediaMp4.response().body.len(), NOOP_1S_MP4.len());
    }

    #[test]
    fn spotify_storage_resolve_targets_only_v1_ads_never_v2_music() {
        assert_eq!(
            classify_cdp_target(
                "https://gew4-spclient.spotify.com/storage-resolve/files/audio/interactive/abc?version=10000000"
            ),
            Some(CdpTarget::SpotifyStorageResolveAd)
        );
        assert_eq!(
            classify_cdp_target(
                "https://gew4-spclient.spotify.com/storage-resolve/v2/files/audio/interactive/10/abc"
            ),
            None
        );

        let raw = r#"{"result":"CDN","cdnurl":["https://audio-ak-spotify-com.akamaized.net/audio/ad"],"fileid":"abc"}"#;
        let (patched, cnt) =
            patch_spotify_storage_resolve_json(raw).expect("должен подменить cdnurl на noop mp4");
        assert_eq!(cnt, 1);
        let v: Value = serde_json::from_str(&patched).unwrap();
        let urls = v["cdnurl"].as_array().unwrap();
        assert_eq!(urls.len(), 1);
        assert!(urls[0]
            .as_str()
            .unwrap()
            .starts_with("data:video/mp4;base64,"));
    }

    #[test]
    fn youtube_pruner_handles_player_json_get_watch_array_and_multipart() {
        // 1. Классический `/youtubei/v1/player`
        let raw = r#"{
            "videoDetails": {"videoId": "dQw4w9WgXcQ", "title": "Track"},
            "streamingData": {"formats": [{"itag": 18}]},
            "adPlacements": [{"adPlacementRenderer": {"foo": 1}}],
            "adSlots": [{"adSlotRenderer": {"bar": 2}}],
            "playerAds": [{"playerLegacyDesktopWatchAdsRenderer": {}}],
            "auxiliaryUi": {
                "messageRenderers": {
                    "bkaEnforcementMessageViewModel": {"text": "Turn off adblock"},
                    "otherHint": {"ok": true}
                }
            }
        }"#;
        let (patched, removed) = prune_youtube_payload(raw).expect("должен вырезать рекламу");
        assert!(removed >= 4);
        let v: Value = serde_json::from_str(&patched).unwrap();
        assert!(v.get("adPlacements").is_none());
        assert!(v.get("adSlots").is_none());
        assert!(v.get("playerAds").is_none());
        assert_eq!(v["videoDetails"]["videoId"], "dQw4w9WgXcQ");
        assert_eq!(
            v["auxiliaryUi"]["messageRenderers"]["otherHint"]["ok"],
            true
        );
        assert!(prune_youtube_payload(&patched).is_none());

        // 2. `/youtubei/v1/get_watch` в виде JSON-массива с XSSI-префиксом
        let arr_raw = ")]}'\n[{\"playerResponse\":{\"videoDetails\":{\"videoId\":\"abc\"},\"adPlacements\":[{\"x\":1}],\"adSlots\":[{\"y\":2}]}},{\"response\":{\"contents\":[{\"richItemRenderer\":{\"content\":{\"adSlotRenderer\":{\"id\":\"ad1\"}}}},{\"richItemRenderer\":{\"content\":{\"videoRenderer\":{\"videoId\":\"ok\"}}}}]}}]";
        let (patched_arr, rem_arr) =
            prune_youtube_payload(arr_raw).expect("должен пропатчить get_watch массив");
        assert!(rem_arr >= 3);
        assert!(patched_arr.starts_with(")]}'\n"));
        assert!(!patched_arr.contains("adPlacements"));
        assert!(!patched_arr.contains("adSlotRenderer"));
        assert!(patched_arr.contains("videoRenderer"));

        // 3. `/youtubei/v1/get_watch` в формате `multipart/mixed`
        let part1 = r#"{"playerResponse":{"videoDetails":{"videoId":"sponge"},"adPlacements":[{"k":1}],"playerAds":[{"p":2}]}}"#;
        let part2 = r#"{"response":{"ok":true}}"#;
        let multipart = format!(
            "--yt_bound\r\nContent-Type: application/json; charset=UTF-8\r\nContent-Length: {}\r\n\r\n{}\r\n--yt_bound\r\nContent-Type: application/json\r\n\r\n{}\r\n--yt_bound--\r\n",
            part1.len(),
            part1,
            part2
        );
        let (patched_mp, rem_mp) =
            prune_youtube_payload(&multipart).expect("должен пропатчить multipart get_watch");
        assert_eq!(rem_mp, 2);
        assert!(!patched_mp.contains("adPlacements"));
        assert!(!patched_mp.contains("playerAds"));
        assert!(patched_mp.contains("\"videoId\":\"sponge\""));
        assert!(patched_mp.contains("--yt_bound--"));
        assert_eq!(
            classify_cdp_target("https://www.youtube.com/youtubei/v1/get_watch?prettyPrint=false"),
            Some(CdpTarget::YouTubePlayerApi)
        );
    }

    #[test]
    fn youtube_page_html_prunes_both_player_response_and_home_feed_ads() {
        let html = r#"<!doctype html><html><script>var ytInitialPlayerResponse = {"videoDetails":{"title":"Brace } inside \"string\" {"},"adPlacements":[{"x":1}],"playerAds":[{"y":2}]};var ytInitialData = {"contents":{"items":[{"richItemRenderer":{"content":{"adSlotRenderer":{"id":"slot1"}}}},{"richItemRenderer":{"content":{"videoRenderer":{"videoId":"sample123"}}}}]}};</script></html>"#;
        let (patched, removed) = prune_youtube_page_html(html).expect("должен пропатчить HTML");
        assert_eq!(removed, 3);
        assert!(!patched.contains("adPlacements"));
        assert!(!patched.contains("playerAds"));
        assert!(!patched.contains("adSlotRenderer"));
        assert!(patched.contains("\"videoId\":\"sample123\""));
        assert!(patched.contains("Brace } inside \\\"string\\\" {"));

        let xss_html = "<html><script>var ytInitialPlayerResponse = {\"videoDetails\":{\"title\":\"bad </script>\u{2028}\u{2029}\"},\"adPlacements\":[{\"x\":1}]};</script></html>";
        let (safe_html, rem) = prune_youtube_page_html(xss_html).expect("должен пропатчить HTML");
        assert_eq!(rem, 1);
        assert!(!safe_html.contains("bad </script>"));
        assert!(safe_html.contains(r"\u003c/script>"));
        assert!(safe_html.contains(r"\u2028"));
        assert!(safe_html.contains(r"\u2029"));
    }

    #[test]
    fn spotify_state_machine_rewires_advance_to_skip_next_and_chained_ads() {
        let live_graph = r#"{
            "state_machine": {
                "tracks": [
                    {"content_type": "AD", "metadata": {"uri": "spotify:ad:promo"}},
                    {"metadata": {"uri": "spotify:track:prev_song"}},
                    {"metadata": {"uri": "spotify:track:cur_song"}},
                    {"metadata": {"uri": "spotify:track:next_song"}}
                ],
                "states": [
                    {"track": 0},
                    {"track": 1},
                    {"track": 2, "transitions": {
                        "advance": {"state_index": 0, "reason": "trackdone"},
                        "skip_next": {"state_index": 4, "reason": "fwdbtn"}
                    }},
                    {"track": 2},
                    {"track": 3}
                ]
            }
        }"#;

        let (patched_live, cnt_live) =
            patch_spotify_state_json(live_graph).expect("должен перешить advance на skip_next");
        assert_eq!(cnt_live, 1);
        let vl: Value = serde_json::from_str(&patched_live).unwrap();
        assert_eq!(
            vl["state_machine"]["states"][2]["transitions"]["advance"]["state_index"],
            4
        );
        assert_eq!(
            vl["state_machine"]["states"][2]["transitions"]["advance"]["reason"],
            "fwdbtn"
        );

        let chained = r#"{
            "state_ref": {"state_index": 1},
            "state_machine": {
                "initial_state_index": 1,
                "tracks": [
                    {"metadata": {"uri": "spotify:track:song1"}},
                    {"metadata": {"uri": "spotify:ad:promo1"}},
                    {"metadata": {"uri": "spotify:ad:promo2", "is_advertisement": true}},
                    {"metadata": {"uri": "spotify:track:song2"}}
                ],
                "states": [
                    {"track": 0, "transitions": {"advance": {"state_index": 1}, "skip_next": {"state_index": 1}}},
                    {"track": 1, "transitions": {"advance": {"state_index": 2}}},
                    {"track": 2, "transitions": {"advance": {"state_index": 3}}},
                    {"track": 3, "transitions": {}}
                ]
            }
        }"#;

        let (patched, count) = patch_spotify_state_json(chained).expect("должен перешить цепочку");
        assert_eq!(count, 4);
        let v: Value = serde_json::from_str(&patched).unwrap();
        assert_eq!(
            v["state_machine"]["states"][0]["transitions"]["advance"]["state_index"],
            3
        );
        assert_eq!(
            v["state_machine"]["states"][0]["transitions"]["skip_next"]["state_index"],
            3
        );
        assert_eq!(v["state_machine"]["initial_state_index"], 3);
        assert_eq!(v["state_ref"]["state_index"], 3);
    }

    #[test]
    fn spotify_state_machine_never_picks_random_state_on_second_wave() {
        let second_wave = r#"{
            "state_machine": {
                "tracks": [
                    {"content_type": "AD", "metadata": {"uri": "spotify:ad:promo"}},
                    {"metadata": {"uri": "spotify:track:prev_song"}},
                    {"metadata": {"uri": "spotify:track:cur_song"}}
                ],
                "states": [
                    {"track": 0},
                    {"track": 0},
                    {"track": 2, "transitions": {
                        "advance": {"state_index": 0},
                        "skip_next": {"state_index": 1}
                    }},
                    {"track": 1}
                ]
            }
        }"#;
        assert!(patch_spotify_state_json(second_wave).is_none());
    }

    #[test]
    fn hls_and_vast_surgeons_strip_ads_without_touching_clean_streams() {
        let m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:6
#EXTINF:6.0,
https://cdn.site.tv/seg001.ts
#EXT-X-CUE-OUT:30
#EXTINF:15.0,
https://cdn.site.tv/ad001.ts
#EXTINF:15.0,
https://cdn.site.tv/ad002.ts
#EXT-X-CUE-IN
#EXTINF:6.0,
https://cdn.site.tv/seg002.ts
";
        let (clean, stripped) = strip_hls_ads(m3u8).expect("должен вырезать CUE-OUT блок");
        assert!(stripped >= 2);
        assert!(clean.contains("seg001.ts"));
        assert!(clean.contains("seg002.ts"));
        assert!(!clean.contains("ad001.ts"));
        assert!(!clean.contains("ad002.ts"));
        assert!(strip_hls_ads(&clean).is_none());

        let vast = r#"<VAST version="3.0"><Ad id="1"><InLine><Creatives><MediaFile>https://ad.mp4</MediaFile></Creatives></InLine></Ad></VAST>"#;
        assert_eq!(
            strip_vast_xml(vast).as_deref(),
            Some("<VAST version=\"3.0\"/>")
        );
        assert!(strip_vast_xml("<VAST version=\"3.0\"/>").is_none());

        // DATERANGE с DURATION и без DISCONTINUITY вырезает ровно окно рекламы и сохраняет ENDLIST
        let m3u8_dr_dur = "\
        #EXTM3U
        #EXTINF:6.0,
        seg1.ts
        #EXT-X-DATERANGE:ID=\"ad1\",CLASS=\"twitch-stitched-ad\",DURATION=10.0
        #EXTINF:5.0,
        ad1.ts
        #EXTINF:5.0,
        ad2.ts
        #EXTINF:6.0,
        seg2.ts
        #EXT-X-ENDLIST
        ";
        let (clean_dur, _) = strip_hls_ads(m3u8_dr_dur).unwrap();
        assert!(clean_dur.contains("seg1.ts"));
        assert!(clean_dur.contains("seg2.ts"));
        assert!(!clean_dur.contains("ad1.ts"));
        assert!(!clean_dur.contains("ad2.ts"));
        assert!(clean_dur.contains("#EXT-X-ENDLIST"));

        // DATERANGE без DURATION и без закрывающего DISCONTINUITY не съедает остаток видео и ENDLIST
        let m3u8_dr_unbounded = "\
        #EXTM3U
        #EXT-X-DATERANGE:ID=\"ad2\",CLASS=\"twitch-stitched-ad\"
        #EXTINF:6.0,
        seg_keep.ts
        #EXT-X-ENDLIST
        ";
        let (clean_unb, _) = strip_hls_ads(m3u8_dr_unbounded).unwrap();
        assert!(clean_unb.contains("seg_keep.ts"));
        assert!(clean_unb.contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn noop_inference_returns_safe_mime_types() {
        assert_eq!(
            infer_noop_kind("https://ads.example.com/tag.js", "script")
                .response()
                .status,
            200
        );
        assert_eq!(
            infer_noop_kind("https://cdn.ru/player/vast.xml", "xmlhttprequest"),
            NoopKind::VastXml
        );
        assert_eq!(
            infer_noop_kind("https://spclient.wg.spotify.com/ad-logic/v1", "fetch"),
            NoopKind::Json
        );
        assert_eq!(
            infer_noop_kind("https://ads.example.com/pixel.gif", "image"),
            NoopKind::ImageGif
        );
        assert_eq!(
            infer_noop_kind("https://adstudio-assets.scdn.co/mp3/ad.mp3", "media"),
            NoopKind::MediaMp4
        );
        assert_eq!(
            infer_noop_kind("https://plapi.cdnvideohub.com/ea/fl.js", "xmlhttprequest"),
            NoopKind::Script
        );
        assert_eq!(
            infer_noop_kind("https://plapi.cdnvideohub.com/ad.html", "xmlhttprequest"),
            NoopKind::EmptyHtml
        );
        assert_eq!(
            infer_noop_kind("https://tube.buzzoola.com/embed", "subdocument"),
            NoopKind::EmptyHtml
        );
    }
}
