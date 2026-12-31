pub mod adblock;
pub mod shield;
pub mod webview;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use opvs_core::{EventBus, ModuleMeta, OpvsModule};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use tracing::info;
use url::Url;

pub use adblock::{AdBlockEngine, AdBlockStats, AdBlockUpdateOutcome, BlockerKind};
pub use shield::proxy::ShieldProxyRuntime;
pub use shield::{NoopKind, ShieldTelemetry};
pub use webview::{WebMouseKind, WebViewHost};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebHotkey {
    ToggleDebug,
    ToggleControl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WebBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebAppKind {
    Spotify,
    YtMusic,
    SoundCloud,
}

impl WebAppKind {
    pub fn home_url(self) -> &'static str {
        match self {
            Self::Spotify => "https://open.spotify.com/",
            Self::YtMusic => "https://music.youtube.com/",
            Self::SoundCloud => "https://soundcloud.com/",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Spotify => "Spotify Web",
            Self::YtMusic => "YouTube Music",
            Self::SoundCloud => "SoundCloud",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "spotify" => Some(Self::Spotify),
            "ytmusic" | "yt-music" => Some(Self::YtMusic),
            "soundcloud" => Some(Self::SoundCloud),
            _ => None,
        }
    }

    pub fn detect_from_url(url: &str) -> Option<Self> {
        let parsed = Url::parse(url.trim()).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed
            .host_str()?
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if host == "open.spotify.com" {
            Some(Self::Spotify)
        } else if host == "music.youtube.com" {
            Some(Self::YtMusic)
        } else if host == "soundcloud.com" || host.ends_with(".soundcloud.com") {
            Some(Self::SoundCloud)
        } else {
            None
        }
    }

    /// Формирует прямую ссылку поиска внутри веб-приложения (для Омнибокса).
    pub fn search_url(self, query: &str) -> String {
        let q = encode_uri_component(query.trim());
        match self {
            Self::Spotify => format!("https://open.spotify.com/search/{q}"),
            Self::YtMusic => format!("https://music.youtube.com/search?q={q}"),
            Self::SoundCloud => format!("https://soundcloud.com/search?q={q}"),
        }
    }
}

fn encode_uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.as_bytes() {
        let is_unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WebVideoAction {
    Play,
    Pause,
    Seek,
    Rate,
}

impl WebVideoAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Play => "PLAY",
            Self::Pause => "PAUSE",
            Self::Seek => "SEEK",
            Self::Rate => "RATE",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "PLAY" => Some(Self::Play),
            "PAUSE" => Some(Self::Pause),
            "SEEK" => Some(Self::Seek),
            "RATE" => Some(Self::Rate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebAppMediaCmd {
    TogglePlay,
    Play,
    Pause,
    Next,
    Prev,
}

impl WebAppMediaCmd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TogglePlay => "TOGGLE",
            Self::Play => "PLAY",
            Self::Pause => "PAUSE",
            Self::Next => "NEXT",
            Self::Prev => "PREV",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WebEvent {
    UrlChanged {
        url: String,
        title: String,
    },
    VideoGrabbed {
        count: u32,
    },
    VideoEvent {
        action: WebVideoAction,
        value: f64,
    },
    VideoProgress {
        url: String,
        title: String,
        position: f64,
        duration: f64,
        paused: bool,
        player_host: String,
    },
    MediaMeta {
        title: String,
        artist: String,
        playing: bool,
    },
    FullscreenChanged(bool),
    ExitFullscreenRequested,
    Hotkey(WebHotkey),
    InitFailed(String),
}

#[derive(Debug, Clone, Default)]
pub struct WebSessionSnapshot {
    pub active_url: Option<String>,
    pub page_title: Option<String>,
    pub webapp: Option<WebAppKind>,
    pub video_grabbed: bool,
    pub fullscreen: bool,
}

#[derive(Default)]
struct SessionState {
    active_url: Option<String>,
    page_title: Option<String>,
    webapp: Option<WebAppKind>,
    video_grabbed: bool,
    fullscreen: bool,
    frame_token: String,
    bridge_nonce: String,
}

struct WebStoreInner {
    active: AtomicBool,
    adblock: AdBlockEngine,
    proxy: ShieldProxyRuntime,
    session: Mutex<SessionState>,
    events: Mutex<VecDeque<WebEvent>>,
}

#[derive(Clone)]
pub struct WebStore {
    inner: Arc<WebStoreInner>,
}

impl WebStore {
    pub fn new(data_dir: PathBuf, blocker: BlockerKind, extension_path: Option<String>) -> Self {
        let adblock = AdBlockEngine::new(data_dir, blocker, extension_path);
        let proxy = ShieldProxyRuntime::new(adblock.clone());
        Self {
            inner: Arc::new(WebStoreInner {
                active: AtomicBool::new(false),
                adblock,
                proxy,
                session: Mutex::new(SessionState::default()),
                events: Mutex::new(VecDeque::with_capacity(64)),
            }),
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::Acquire)
    }

    pub fn set_active(&self, active: bool) {
        self.inner.active.store(active, Ordering::Release);
    }

    pub fn adblock(&self) -> &AdBlockEngine {
        &self.inner.adblock
    }

    pub fn proxy(&self) -> &ShieldProxyRuntime {
        &self.inner.proxy
    }

    pub fn snapshot(&self) -> WebSessionSnapshot {
        let st = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
        WebSessionSnapshot {
            active_url: st.active_url.clone(),
            page_title: st.page_title.clone(),
            webapp: st.webapp,
            video_grabbed: st.video_grabbed,
            fullscreen: st.fullscreen,
        }
    }

    pub fn current_url(&self) -> Option<String> {
        self.inner
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_url
            .clone()
    }

    pub fn rotate_session_tokens(&self) -> (String, String) {
        let frame_token = random_hex(12);
        let bridge_nonce = random_hex(16);
        let mut st = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
        st.frame_token = frame_token.clone();
        st.bridge_nonce = bridge_nonce.clone();
        (frame_token, bridge_nonce)
    }

    pub fn frame_token(&self) -> Option<String> {
        let st = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
        if st.frame_token.is_empty() {
            None
        } else {
            Some(st.frame_token.clone())
        }
    }

    pub fn set_current_url(&self, url: &str) {
        let _ = self.update_navigation(url, None);
    }

    /// Обновляет текущий URL (и заголовок) с учётом SPA-переходов.
    /// Возвращает `true`, если URL действительно изменился.
    pub fn update_navigation(&self, url: &str, title: Option<&str>) -> bool {
        let clean_url = url.trim();
        if !is_safe_http_url(clean_url) {
            return false;
        }
        let url_changed = {
            let mut st = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
            let changed = st
                .active_url
                .as_deref()
                .map(|prev| !urls_match(prev, clean_url))
                .unwrap_or(true);
            st.active_url = Some(clean_url.to_string());
            st.webapp = WebAppKind::detect_from_url(clean_url);
            if changed {
                st.video_grabbed = false;
                st.page_title = None;
            }
            if let Some(raw_title) = title {
                let trimmed = raw_title.trim();
                if !trimmed.is_empty() {
                    st.page_title = Some(trimmed.chars().take(120).collect());
                }
            }
            changed
        };
        self.inner
            .proxy
            .set_active_page_url(Some(clean_url.to_string()));
        url_changed
    }

    pub fn set_video_grabbed(&self, grabbed: bool) {
        self.inner
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .video_grabbed = grabbed;
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.inner
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fullscreen = fullscreen;
    }

    pub fn clear_session(&self) {
        {
            let mut st = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
            st.active_url = None;
            st.page_title = None;
            st.webapp = None;
            st.video_grabbed = false;
            st.fullscreen = false;
            st.frame_token.clear();
            st.bridge_nonce.clear();
        }
        self.inner
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.inner.proxy.set_active_page_url(None);
    }

    pub fn push_event(&self, event: WebEvent) {
        let mut q = self.inner.events.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= 128 {
            q.pop_front();
        }
        q.push_back(event);
    }

    pub fn drain_events(&self) -> Vec<WebEvent> {
        let mut q = self.inner.events.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    }
}

pub struct WebModule {
    store: WebStore,
    running: bool,
}

impl WebModule {
    pub fn new(store: WebStore) -> Self {
        Self {
            store,
            running: false,
        }
    }
}

impl OpvsModule for WebModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta {
            id: "mod-web",
            name: "Веб-плеер, Web-Apps и AdBlock",
            description:
                "Кино/аниме-сайты, Spotify Web (Widevine DRM) и OPVS Shield v2 (MITM-прокси + Rust)",
        }
    }

    fn start(&mut self, _bus: &EventBus) -> Result<()> {
        self.store.set_active(true);
        self.running = true;
        info!("mod-web: запущен (OPVS Shield загрузится лениво при открытии веба)");
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.store.set_active(false);
        self.store.proxy().shutdown();
        self.store.clear_session();
        self.running = false;
        info!("mod-web: остановлен");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

pub fn is_safe_http_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 2048 {
        return false;
    }
    match Url::parse(s) {
        Ok(u) => matches!(u.scheme(), "http" | "https") && u.host_str().is_some(),
        Err(_) => false,
    }
}

/// Нормализует введённую пользователем ссылку (добавляет https:// если опущена схема).
pub fn normalize_web_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else if trimmed.contains('.') {
        format!("https://{trimmed}")
    } else {
        return None;
    };

    if is_safe_http_url(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

/// Сравнивает два HTTP(S) URL без учёта регистра хоста и хвостового слэша.
pub fn urls_match(a: &str, b: &str) -> bool {
    let na = a.trim().trim_end_matches('/');
    let nb = b.trim().trim_end_matches('/');
    if na.eq_ignore_ascii_case(nb) {
        return true;
    }
    match (Url::parse(na), Url::parse(nb)) {
        (Ok(ua), Ok(ub)) => {
            ua.scheme() == ub.scheme()
                && ua.host_str() == ub.host_str()
                && ua.port_or_known_default() == ub.port_or_known_default()
                && ua.path().trim_end_matches('/') == ub.path().trim_end_matches('/')
                && ua.query() == ub.query()
        }
        _ => false,
    }
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adblock::{extract_zip_safe, parse_domain_line};
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "opvs_mod_web_{tag}_{}_{}",
            std::process::id(),
            random_hex(4)
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn adblock_native_engine_blocks_ads_spotify_and_supports_cosmetics_and_whitelist() {
        assert_eq!(
            parse_domain_line("||ads.example.com^$third-party"),
            Some("ads.example.com".to_string())
        );
        assert_eq!(
            parse_domain_line("0.0.0.0 tracker.evil.ru"),
            Some("tracker.evil.ru".to_string())
        );
        assert_eq!(parse_domain_line("@@||allowed.com^"), None);
        assert_eq!(parse_domain_line("! comment line"), None);

        let dir = temp_test_dir("adblock");
        let engine = AdBlockEngine::new(dir.clone(), BlockerKind::Builtin, None);

        assert!(engine.check_request(
            "https://sub.doubleclick.net/pixel.js",
            "https://example.org/item/1",
            "script"
        ));
        assert!(engine.check_request(
            "https://adstudio-assets.scdn.co/audio/promo.mp3",
            "https://open.spotify.com/",
            "media"
        ));
        assert!(!engine.check_request(
            "https://spclient.wg.spotify.com/ads/v2/config",
            "https://open.spotify.com/",
            "xmlhttprequest"
        ));
        assert!(!engine.check_request(
            "https://spclient.wg.spotify.com/widevine-license/v1/audio/license",
            "https://open.spotify.com/",
            "xmlhttprequest"
        ));
        assert!(engine.is_blocked("https://site.ru/player/vast.xml?id=1"));
        assert!(!engine.is_blocked("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!engine.is_blocked("https://rr1---sn.googlevideo.com/videoplayback"));
        assert!(!engine.is_blocked("https://example.org/catalog/item/test"));

        // Косметический CSS для Spotify Web
        let css = engine
            .cosmetic_css_for_url("https://open.spotify.com/")
            .expect("должен вернуть косметические селекторы для Spotify");
        assert!(css.contains("ad-slot-container"));

        // Белый список отключает блокировку и косметику на домене
        assert!(engine.toggle_whitelist_host("https://open.spotify.com/"));
        assert!(!engine.check_request(
            "https://adstudio-assets.scdn.co/audio/promo.mp3",
            "https://open.spotify.com/",
            "media"
        ));
        assert!(engine
            .cosmetic_css_for_url("https://open.spotify.com/")
            .is_none());
        assert!(!engine.toggle_whitelist_host("open.spotify.com"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webapp_detection_and_search_urls_work() {
        assert_eq!(
            WebAppKind::detect_from_url("https://open.spotify.com/playlist/123"),
            Some(WebAppKind::Spotify)
        );
        assert_eq!(
            WebAppKind::detect_from_url("https://music.youtube.com/watch?v=abc"),
            Some(WebAppKind::YtMusic)
        );
        assert_eq!(
            WebAppKind::detect_from_url("https://example.org/catalog"),
            None
        );
        assert_eq!(
            WebAppKind::detect_from_url("https://example.com/?next=https://open.spotify.com/"),
            None
        );
        assert_eq!(
            WebAppKind::Spotify.search_url("Sample Artist Track"),
            "https://open.spotify.com/search/Sample%20Artist%20Track"
        );
    }

    #[test]
    fn url_validation_normalization_and_matching_work() {
        assert_eq!(
            normalize_web_url("example.org/item/123"),
            Some("https://example.org/item/123".to_string())
        );
        assert_eq!(
            normalize_web_url("https://animejoy.ru/tv-serialy/1"),
            Some("https://animejoy.ru/tv-serialy/1".to_string())
        );
        assert_eq!(normalize_web_url("javascript:alert(1)"), None);
        assert_eq!(normalize_web_url("file:///C:/Windows/win.ini"), None);
        assert_eq!(normalize_web_url("просто поисковый запрос"), None);

        assert!(urls_match(
            "https://www.youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc/"
        ));
        assert!(!urls_match(
            "https://www.youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=xyz"
        ));
    }

    #[test]
    fn zip_extraction_allows_clean_archive_and_rejects_traversal() {
        let dir = temp_test_dir("zip_ok");
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            zw.start_file("ext/manifest.json", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(br#"{"manifest_version":3}"#).unwrap();
            zw.finish().unwrap();
        }
        extract_zip_safe(cursor.get_ref(), &dir).unwrap();
        assert!(dir.join("ext/manifest.json").is_file());

        let mut bad_cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut bad_cursor);
            zw.start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"nope").unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_zip_safe(bad_cursor.get_ref(), &dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_navigation_events_and_clear_session_work() {
        let dir = temp_test_dir("store");
        let store = WebStore::new(dir.clone(), BlockerKind::Builtin, None);
        let mut module = WebModule::new(store.clone());
        let bus = EventBus::new(16);

        assert!(!store.is_active());
        module.start(&bus).unwrap();
        assert!(store.is_active());
        assert!(module.is_running());

        let proxy_args = store.proxy().ensure_started().unwrap();
        assert_eq!(proxy_args.len(), 2);
        assert!(store.proxy().is_running());

        let (tok1, nonce1) = store.rotate_session_tokens();
        let (tok2, nonce2) = store.rotate_session_tokens();
        assert_eq!(tok1.len(), 24);
        assert_eq!(nonce1.len(), 32);
        assert_ne!(tok1, tok2);
        assert_ne!(nonce1, nonce2);

        assert!(store.update_navigation(
            "https://www.youtube.com/watch?v=1",
            Some("Video 1 - YouTube")
        ));
        store.set_video_grabbed(true);
        // Обновление только заголовка на том же URL не сбрасывает video_grabbed
        assert!(
            !store.update_navigation("https://www.youtube.com/watch?v=1", Some("Updated Title"))
        );
        let snap = store.snapshot();
        assert!(snap.video_grabbed);
        assert_eq!(snap.page_title.as_deref(), Some("Updated Title"));

        // SPA-переход на другое видео сбрасывает video_grabbed
        assert!(store.update_navigation("https://www.youtube.com/watch?v=2", Some("Video 2")));
        assert!(!store.snapshot().video_grabbed);

        store.push_event(WebEvent::VideoEvent {
            action: WebVideoAction::Seek,
            value: 142.5,
        });
        assert_eq!(store.drain_events().len(), 1);
        assert!(store.drain_events().is_empty());

        store.clear_session();
        assert!(store.frame_token().is_none());
        assert!(store.snapshot().active_url.is_none());

        module.stop().unwrap();
        assert!(!store.is_active());
        assert!(!store.proxy().is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
