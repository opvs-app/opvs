use http::header::{ACCEPT, CONNECTION, ORIGIN, REFERER, UPGRADE};
use http::{HeaderMap, Method};

/// Классифицированные метаданные перехваченного запроса для фильтрации (`adblock-rust`,
/// `$replace`, `$removeparam`, `$csp`, хирурги ответов).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestMeta {
    pub url: String,
    pub method: String,
    pub source_url: String,
    pub resource_type: &'static str,
    pub origin: Option<String>,
    pub is_websocket: bool,
}

/// Строит `RequestMeta` на основе полного URL, метода и заголовков запроса.
///
/// В Chromium/WebView2 на всех HTTPS-запросах присутствуют нативные `Sec-Fetch-Dest`,
/// `Sec-Fetch-Mode`, `Referer` и `Origin`, что позволяет точно различать вложенные
/// кросс-доменные `<iframe>` (`subdocument`), воркеры (`script`), `<audio>`/`<video>` (`media`)
/// и `fetch`/`XHR` (`xmlhttprequest`).
pub fn classify_request(url: &str, method: &Method, headers: &HeaderMap) -> RequestMeta {
    let is_ws =
        is_websocket_upgrade(headers) || url.starts_with("ws://") || url.starts_with("wss://");
    let resource_type = if is_ws {
        "websocket"
    } else {
        infer_resource_type(url, headers)
    };
    let origin = extract_origin(headers);
    let source_url = infer_source_url(url, headers, origin.as_deref());

    RequestMeta {
        url: url.to_string(),
        method: method.as_str().to_string(),
        source_url,
        resource_type,
        origin,
        is_websocket: is_ws,
    }
}

/// Проверяет, является ли HTTP/1.1 запрос рукопожатием `Upgrade: websocket`.
pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let has_ws_upgrade = headers.get_all(UPGRADE).iter().any(|val| {
        val.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("websocket"))
        })
    });
    if !has_ws_upgrade {
        return false;
    }

    headers.get_all(CONNECTION).iter().any(|val| {
        val.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
    })
}

/// Извлекает чистый заголовок `Origin` для корректного CORS в синтетических ответах.
pub fn extract_origin(headers: &HeaderMap) -> Option<String> {
    let raw = header_str(headers, ORIGIN.as_str())?;
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("null")
        || raw.contains(['\r', '\n'])
        || !(raw.starts_with("http://") || raw.starts_with("https://"))
    {
        return None;
    }
    Some(raw.to_string())
}

fn infer_source_url(url: &str, headers: &HeaderMap, origin: Option<&str>) -> String {
    if let Some(referer) = header_str(headers, REFERER.as_str()) {
        if referer.starts_with("http://") || referer.starts_with("https://") {
            return referer.to_string();
        }
    }
    if let Some(orig) = origin {
        return orig.to_string();
    }
    url.to_string()
}

fn infer_resource_type(url: &str, headers: &HeaderMap) -> &'static str {
    // 1. Приоритет — стандартные Fetch Metadata заголовки Chromium
    if let Some(dest) = header_str(headers, "sec-fetch-dest") {
        let mapped = match dest.to_ascii_lowercase().as_str() {
            "document" => Some("document"),
            "iframe" | "frame" | "fencedframe" => Some("subdocument"),
            "script" | "worker" | "sharedworker" | "serviceworker" | "audioworklet"
            | "paintworklet" | "xslt" => Some("script"),
            "style" => Some("stylesheet"),
            "image" => Some("image"),
            "audio" | "video" | "track" => Some("media"),
            "font" => Some("font"),
            "object" | "embed" => Some("object"),
            "report" => Some("ping"),
            "empty" => {
                if header_str(headers, "sec-fetch-mode")
                    .is_some_and(|m| m.eq_ignore_ascii_case("websocket"))
                {
                    Some("websocket")
                } else {
                    Some("xmlhttprequest")
                }
            }
            "manifest" => Some("other"),
            _ => None,
        };
        if let Some(res_type) = mapped {
            return res_type;
        }
    }

    // 2. Классический XHR-маркер
    if header_str(headers, "x-requested-with")
        .is_some_and(|v| v.eq_ignore_ascii_case("xmlhttprequest"))
    {
        return "xmlhttprequest";
    }

    if header_str(headers, "sec-fetch-mode").is_some_and(|v| v.eq_ignore_ascii_case("navigate")) {
        return "document";
    }

    // 3. Эвристика по `Accept` (для plain HTTP и нестандартных клиентов)
    if let Some(accept) = header_str(headers, ACCEPT.as_str()) {
        let low = accept.to_ascii_lowercase();
        let primary = low.split(',').next().unwrap_or("").trim();
        if primary.starts_with("text/html") || primary.starts_with("application/xhtml+xml") {
            return "document";
        }
        if primary.starts_with("text/css") {
            return "stylesheet";
        }
        if primary.starts_with("image/") {
            return "image";
        }
        if primary.starts_with("video/") || primary.starts_with("audio/") {
            return "media";
        }
        if primary.starts_with("font/") {
            return "font";
        }
        if primary.starts_with("application/json")
            || primary.starts_with("application/xml")
            || primary.starts_with("text/xml")
        {
            return "xmlhttprequest";
        }
    }

    // 4. Фолбэк по расширению пути URL
    infer_from_url_extension(url)
}

fn infer_from_url_extension(url: &str) -> &'static str {
    let low = url.to_ascii_lowercase();
    let path = low.split(['?', '#']).next().unwrap_or(&low);
    let last_seg = path.rsplit('/').next().unwrap_or("");
    let Some((_, ext)) = last_seg.rsplit_once('.') else {
        return "other";
    };

    match ext {
        "js" | "mjs" | "cjs" => "script",
        "css" => "stylesheet",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "avif" | "bmp" => "image",
        "mp4" | "m4v" | "webm" | "mov" | "mp3" | "m4a" | "ogg" | "aac" | "flac" | "ts" | "m4s" => {
            "media"
        }
        "woff" | "woff2" | "ttf" | "otf" | "eot" => "font",
        "json" | "xml" | "m3u8" | "mpd" => "xmlhttprequest",
        "html" | "htm" => "document",
        _ => "other",
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::{HeaderName, HeaderValue};

    #[test]
    fn classifies_nested_iframe_media_xhr_and_worker_via_sec_fetch_dest() {
        let mut h_iframe = HeaderMap::new();
        h_iframe.insert(
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("iframe"),
        );
        h_iframe.insert(
            REFERER,
            HeaderValue::from_static("https://fsst.online/embed/123"),
        );
        let meta = classify_request(
            "https://incvideo1.online/player?id=42",
            &Method::GET,
            &h_iframe,
        );
        assert_eq!(meta.resource_type, "subdocument");
        assert_eq!(meta.source_url, "https://fsst.online/embed/123");
        assert!(!meta.is_websocket);

        // Spotify: `<audio>` (`media`) vs `fetch()` (`xmlhttprequest`)
        let mut h_media = HeaderMap::new();
        h_media.insert(
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("audio"),
        );
        h_media.insert(ORIGIN, HeaderValue::from_static("https://open.spotify.com"));
        let m_media = classify_request(
            "https://audio-fa.scdn.co/mp3/ad_spot.mp3",
            &Method::GET,
            &h_media,
        );
        assert_eq!(m_media.resource_type, "media");
        assert_eq!(m_media.source_url, "https://open.spotify.com");
        assert_eq!(m_media.origin.as_deref(), Some("https://open.spotify.com"));

        let mut h_fetch = HeaderMap::new();
        h_fetch.insert(
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("empty"),
        );
        let m_fetch = classify_request(
            "https://audio-fa.scdn.co/audio/real_track",
            &Method::GET,
            &h_fetch,
        );
        assert_eq!(m_fetch.resource_type, "xmlhttprequest");

        let mut h_worker = HeaderMap::new();
        h_worker.insert(
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("serviceworker"),
        );
        let m_worker = classify_request("https://site.test/sw.js", &Method::GET, &h_worker);
        assert_eq!(m_worker.resource_type, "script");
    }

    #[test]
    fn detects_websocket_upgrade_and_fallback_heuristics() {
        let mut h_ws = HeaderMap::new();
        h_ws.insert(CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
        h_ws.insert(UPGRADE, HeaderValue::from_static("websocket"));
        h_ws.insert(ORIGIN, HeaderValue::from_static("https://open.spotify.com"));
        let meta = classify_request(
            "https://dealer.spotify.com/?access_token=abc",
            &Method::GET,
            &h_ws,
        );
        assert!(meta.is_websocket);
        assert_eq!(meta.resource_type, "websocket");
        assert_eq!(meta.source_url, "https://open.spotify.com");

        // Фолбэк без Sec-Fetch-Dest по расширению и Accept
        let mut h_plain = HeaderMap::new();
        h_plain.insert(ACCEPT, HeaderValue::from_static("text/css,*/*;q=0.1"));
        let m_css = classify_request("http://site.test/theme", &Method::GET, &h_plain);
        assert_eq!(m_css.resource_type, "stylesheet");

        let m_xml = classify_request(
            "http://v2.plrjs.org/vast.xml?id=1",
            &Method::GET,
            &HeaderMap::new(),
        );
        assert_eq!(m_xml.resource_type, "xmlhttprequest");
    }

    #[test]
    fn extract_origin_rejects_null_and_invalid_schemes() {
        let mut h = HeaderMap::new();
        h.insert(ORIGIN, HeaderValue::from_static("null"));
        assert!(extract_origin(&h).is_none());

        h.insert(ORIGIN, HeaderValue::from_static("file:///C:/test.html"));
        assert!(extract_origin(&h).is_none());

        h.insert(ORIGIN, HeaderValue::from_static("https://animejoya.ru"));
        assert_eq!(extract_origin(&h).as_deref(), Some("https://animejoya.ru"));
    }
}
