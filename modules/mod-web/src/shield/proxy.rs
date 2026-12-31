use std::collections::HashSet;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use http::header::{HeaderValue, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use http::{HeaderMap, StatusCode};
use opvs_shield_proxy::{
    ExtendedRulesEngine, ProxyConfig, ProxyHandle, ProxyInterceptor, ProxyServer,
    ProxyStatsSnapshot, RequestAction, RequestMeta, ResponsePlan, ResponseRewrite,
    SyntheticResponse,
};
use tracing::{debug, info};

use crate::adblock::{AdBlockEngine, BlockDecision, BlockerKind};
use crate::shield::{should_inspect_surgeon_target, transform_response, NoopKind};

const PROXY_WORKER_THREADS: usize = 2;
const PROXY_MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(600);
const LOG_BUDGET_PER_HOST: usize = 60;

#[derive(Default)]
struct ProxyLogBudget {
    host: String,
    logged: HashSet<String>,
}

impl ProxyLogBudget {
    fn should_log(&mut self, page_host: &str, key: &str) -> bool {
        if !page_host.is_empty() && self.host != page_host {
            self.host = page_host.to_string();
            self.logged.clear();
        }
        if self.logged.len() >= LOG_BUDGET_PER_HOST {
            return false;
        }
        self.logged.insert(key.to_string())
    }
}

fn extract_host_norm(url: &str) -> String {
    let low = url.trim().to_ascii_lowercase();
    let rest = low.split_once("://").map(|(_, r)| r).unwrap_or(&low);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("");
    host.strip_prefix("www.").unwrap_or(host).to_string()
}

/// Перехватчик OPVS Shield для локального TLS MITM-прокси `opvs-shield-proxy`.
///
/// Обеспечивает сквозную фильтрацию всех уровней вложенных кросс-доменных `<iframe>`,
/// воркеров, WebSocket, `$redirect=`, безопасных Noop-ответов (включая `noop-1s.mp4`),
/// `$removeparam=`, `$csp=`, `$replace=`, HTML-фильтрации (`$$` / `##^`) и транспортную
/// хирургию ответов YouTube, Spotify Web, HLS и VAST.
pub struct ShieldProxyInterceptor {
    adblock: AdBlockEngine,
    active_page_url: Arc<RwLock<Option<String>>>,
    log_budget: Mutex<ProxyLogBudget>,
    #[cfg(test)]
    extended_override: Option<Arc<ExtendedRulesEngine>>,
}

impl ShieldProxyInterceptor {
    pub fn new(adblock: AdBlockEngine, active_page_url: Arc<RwLock<Option<String>>>) -> Self {
        Self {
            adblock,
            active_page_url,
            log_budget: Mutex::new(ProxyLogBudget::default()),
            #[cfg(test)]
            extended_override: None,
        }
    }

    #[cfg(test)]
    fn with_extended_override(
        adblock: AdBlockEngine,
        active_page_url: Arc<RwLock<Option<String>>>,
        extended: Arc<ExtendedRulesEngine>,
    ) -> Self {
        Self {
            adblock,
            active_page_url,
            log_budget: Mutex::new(ProxyLogBudget::default()),
            extended_override: Some(extended),
        }
    }

    fn extended_rules(&self) -> Arc<ExtendedRulesEngine> {
        #[cfg(test)]
        if let Some(ref ext) = self.extended_override {
            return Arc::clone(ext);
        }
        self.adblock.extended_rules()
    }

    fn current_page_url(&self) -> Option<String> {
        self.active_page_url
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn is_active_page_whitelisted(&self) -> bool {
        self.current_page_url()
            .as_deref()
            .is_some_and(|u| self.adblock.is_host_whitelisted(u))
    }

    fn effective_source_url(&self, req: &RequestMeta) -> String {
        if !req.source_url.is_empty() && req.source_url != req.url {
            return req.source_url.clone();
        }
        if req.resource_type != "document" {
            if let Some(page) = self.current_page_url() {
                if !page.is_empty() {
                    return page;
                }
            }
        }
        req.source_url.clone()
    }

    fn log_key(url: &str) -> String {
        url.split('?')
            .next()
            .unwrap_or(url)
            .chars()
            .take(96)
            .collect()
    }

    fn record_log(&self, key: &str) -> bool {
        let page_host = self
            .current_page_url()
            .as_deref()
            .map(extract_host_norm)
            .unwrap_or_default();
        self.log_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_log(&page_host, key)
    }
}

impl ProxyInterceptor for ShieldProxyInterceptor {
    fn on_request(&self, req: &RequestMeta, _headers: &mut HeaderMap) -> RequestAction {
        if self.adblock.active_blocker() != BlockerKind::Builtin {
            return RequestAction::Allow;
        }
        if req.method.eq_ignore_ascii_case("OPTIONS") {
            return RequestAction::Allow;
        }
        if self.is_active_page_whitelisted() {
            return RequestAction::Allow;
        }

        let source_url = self.effective_source_url(req);
        match self
            .adblock
            .evaluate_request(&req.url, &source_url, req.resource_type, &req.method)
        {
            BlockDecision::Allow => {
                // Применяем `$removeparam=` к разрешённым запросам с query-параметрами
                let ext = self.extended_rules();
                if let Some((cleaned_url, removed)) =
                    ext.apply_removeparam(&req.url, &source_url, req.resource_type)
                {
                    self.adblock
                        .shield_counters()
                        .record_params_stripped(removed);
                    let short = Self::log_key(&req.url);
                    if self.record_log(&format!("rp:{short}")) {
                        info!(
                            res_type = req.resource_type,
                            removed,
                            url = %short,
                            "OPVS Shield proxy stripped params ($removeparam)"
                        );
                    }
                    return RequestAction::RewriteUrl(cleaned_url);
                }
                RequestAction::Allow
            }
            BlockDecision::Redirect(payload) => {
                self.adblock.inc_blocked_count();
                self.adblock.shield_counters().record_redirect();

                let short = Self::log_key(&req.url);
                if self.record_log(&short) {
                    info!(
                        res_type = req.resource_type,
                        mime = %payload.content_type,
                        url = %short,
                        "OPVS Shield proxy redirect"
                    );
                }

                if req.is_websocket {
                    RequestAction::Block
                } else {
                    RequestAction::Respond(SyntheticResponse::ok(
                        payload.content_type,
                        payload.body,
                    ))
                }
            }
            BlockDecision::ReplaceNoop(kind) => {
                self.adblock.inc_blocked_count();
                self.adblock.shield_counters().record_noop();

                let short = Self::log_key(&req.url);
                if kind == NoopKind::MediaMp4 {
                    info!(
                        res_type = req.resource_type,
                        url = %short,
                        "OPVS Shield proxy replaced ad media with noop-1s.mp4"
                    );
                } else if self.record_log(&short) {
                    info!(
                        res_type = req.resource_type,
                        kind = ?kind,
                        url = %short,
                        "OPVS Shield proxy noop"
                    );
                }

                if req.is_websocket {
                    return RequestAction::Block;
                }

                let noop = kind.response();
                let status = u16::try_from(noop.status)
                    .ok()
                    .and_then(|c| StatusCode::from_u16(c).ok())
                    .unwrap_or(StatusCode::OK);
                RequestAction::Respond(SyntheticResponse::new(status, noop.content_type, noop.body))
            }
        }
    }

    fn on_response_headers(
        &self,
        req: &RequestMeta,
        status: StatusCode,
        headers: &mut HeaderMap,
    ) -> ResponsePlan {
        if self.adblock.active_blocker() != BlockerKind::Builtin {
            return ResponsePlan::Stream;
        }
        if self.is_active_page_whitelisted() {
            return ResponsePlan::Stream;
        }
        if !status.is_success() {
            return ResponsePlan::Stream;
        }

        let source_url = self.effective_source_url(req);

        // 1. Инъекция директив `$csp=` в HTML-документы и вложенные `<iframe>`
        if req.resource_type == "document" || req.resource_type == "subdocument" {
            if let Some(csp) =
                self.adblock
                    .csp_directives(&req.url, &source_url, req.resource_type, &req.method)
            {
                if let Ok(val) = HeaderValue::from_str(&csp) {
                    headers.append(CONTENT_SECURITY_POLICY, val);
                    self.adblock.shield_counters().record_csp_injected();
                    debug!(
                        res_type = req.resource_type,
                        url = %Self::log_key(&req.url),
                        csp = %csp,
                        "OPVS Shield proxy injected $csp directive"
                    );
                }
            }
        }

        // 2. Буферизуем тело только для целевых ответов Response Surgeon (YouTube / Spotify / HLS / VAST)
        // или при точном совпадении с `$replace=` / HTML-фильтрацией (`$$` / `##^`).
        if !req.method.eq_ignore_ascii_case("HEAD") && !req.method.eq_ignore_ascii_case("OPTIONS") {
            let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());

            if should_inspect_surgeon_target(&req.url, &req.method, status.as_u16(), content_type)
                .is_some()
            {
                return ResponsePlan::BufferAndTransform {
                    max_bytes: PROXY_MAX_BUFFER_BYTES,
                };
            }

            if self.extended_rules().should_buffer_response(
                &req.url,
                &source_url,
                req.resource_type,
                content_type,
            ) {
                return ResponsePlan::BufferAndTransform {
                    max_bytes: PROXY_MAX_BUFFER_BYTES,
                };
            }
        }

        ResponsePlan::Stream
    }

    fn on_response_body(
        &self,
        req: &RequestMeta,
        status: StatusCode,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Option<ResponseRewrite> {
        if self.adblock.active_blocker() != BlockerKind::Builtin
            || !status.is_success()
            || self.is_active_page_whitelisted()
            || body.is_empty()
        {
            return None;
        }

        let text = std::str::from_utf8(body).ok()?;
        let source_url = self.effective_source_url(req);
        let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());

        let mut current: Option<String> = None;
        let mut content_type_override: Option<&'static str> = None;

        // 1. Расширенные правила фильтр-листов (`$replace=` и HTML-фильтрация `$$` / `##^`)
        if let Some(result) = self.extended_rules().transform_response(
            &req.url,
            &source_url,
            req.resource_type,
            content_type,
            text,
        ) {
            if result.replace_applied > 0 {
                self.adblock.inc_blocked_count();
                self.adblock
                    .shield_counters()
                    .record_body_replaced(result.replace_applied);
            }
            if result.html_removed > 0 {
                self.adblock.inc_blocked_count();
                self.adblock
                    .shield_counters()
                    .record_html_filtered(result.html_removed);
            }

            let short = Self::log_key(&req.url);
            if self.record_log(&format!("tx:{short}")) {
                let rules_preview = result.matched_rules.join(" | ");
                info!(
                    res_type = req.resource_type,
                    replaced = result.replace_applied,
                    html_removed = result.html_removed,
                    rules = %rules_preview,
                    url = %short,
                    "OPVS Shield proxy transformed response ($replace/HTML)"
                );
            }
            current = Some(result.body);
        }

        // 2. Транспортная хирургия ответов (YouTube JSON/multipart/HTML, Spotify state_machine/storage-resolve, HLS, VAST)
        if should_inspect_surgeon_target(&req.url, &req.method, status.as_u16(), content_type)
            .is_some()
        {
            let surgeon_input = current.as_deref().unwrap_or(text);
            if let Some(outcome) = transform_response(
                &req.url,
                surgeon_input,
                Some(self.adblock.shield_counters()),
            ) {
                self.adblock.inc_blocked_count();
                let short = Self::log_key(&req.url);
                info!(
                    target = ?outcome.target,
                    removed = outcome.removed_count,
                    url = %short,
                    "OPVS Shield proxy surgeon patched response"
                );
                current = Some(outcome.body);
                if let Some(ct) = outcome.content_type_override {
                    content_type_override = Some(ct);
                }
            }
        }

        let rewritten_body = current?;
        let mut rewrite = ResponseRewrite::new(rewritten_body.into_bytes());
        if let Some(ct) = content_type_override {
            rewrite = rewrite.with_content_type(ct);
        }
        Some(rewrite)
    }
}

struct RunningProxy {
    handle: ProxyHandle,
    runtime: tokio::runtime::Runtime,
}

/// Управляет жизненным циклом локального `opvs-shield-proxy` внутри `mod-web`.
/// Выделен в собственный `tokio::runtime::Runtime` (2 потока), не создаёт циклов `Arc`
/// и гарантированно останавливается при `shutdown()` / `Drop`.
#[derive(Clone)]
pub struct ShieldProxyRuntime {
    adblock: AdBlockEngine,
    active_page_url: Arc<RwLock<Option<String>>>,
    running: Arc<Mutex<Option<RunningProxy>>>,
}

impl ShieldProxyRuntime {
    pub fn new(adblock: AdBlockEngine) -> Self {
        Self {
            adblock,
            active_page_url: Arc::new(RwLock::new(None)),
            running: Arc::new(Mutex::new(None)),
        }
    }

    /// Синхронизирует URL активной вкладки для корректного whitelist и фолбэка `source_url`.
    pub fn set_active_page_url(&self, url: Option<String>) {
        *self
            .active_page_url
            .write()
            .unwrap_or_else(|e| e.into_inner()) = url;
    }

    /// Лениво запускает локальный MITM-прокси на `127.0.0.1:0` (или возвращает аргументы
    /// уже работающего экземпляра): `--proxy-server` + `--ignore-certificate-errors-spki-list`.
    pub fn ensure_started(&self) -> Result<Vec<String>> {
        let mut guard = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.as_ref() {
            return Ok(active.handle.webview2_proxy_args());
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(PROXY_WORKER_THREADS)
            .thread_name("opvs-shield-proxy")
            .enable_all()
            .build()
            .context("не удалось создать Tokio runtime для opvs-shield-proxy")?;

        let interceptor = Arc::new(ShieldProxyInterceptor::new(
            self.adblock.clone(),
            Arc::clone(&self.active_page_url),
        ));

        let config = ProxyConfig::default().with_max_buffer_bytes(PROXY_MAX_BUFFER_BYTES);
        let handle = runtime
            .block_on(ProxyServer::start(config, interceptor))
            .context("не удалось запустить локальный TLS MITM-прокси OPVS Shield")?;

        let args = handle.webview2_proxy_args();
        info!(
            addr = %handle.local_addr(),
            "OPVS Shield v2 local MITM proxy active"
        );

        *guard = Some(RunningProxy { handle, runtime });
        Ok(args)
    }

    pub fn is_running(&self) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn webview2_args(&self) -> Option<Vec<String>> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|active| active.handle.webview2_proxy_args())
    }

    pub fn stats(&self) -> Option<ProxyStatsSnapshot> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|active| active.handle.stats())
    }

    /// Аккуратно гасит прокси и его Tokio runtime без подвисания процесса.
    pub fn shutdown(&self) {
        let active = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        if let Some(RunningProxy { handle, runtime }) = active {
            let addr = handle.local_addr();
            runtime.block_on(handle.shutdown());
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
            info!(addr = %addr, "OPVS Shield v2 local MITM proxy stopped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_adblock(tag: &str) -> (AdBlockEngine, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "opvs_shield_proxy_test_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        (
            AdBlockEngine::new(dir.clone(), BlockerKind::Builtin, None),
            dir,
        )
    }

    #[test]
    fn interceptor_blocks_nested_iframe_ads_websocket_and_respects_page_whitelist() {
        let (ab, dir) = test_adblock("nested");
        let page_url = Arc::new(RwLock::new(Some(
            "https://animejoya.ru/tv-serialy/1.html".to_string(),
        )));
        let interceptor = ShieldProxyInterceptor::new(ab.clone(), Arc::clone(&page_url));

        // Вложенный кросс-доменный iframe A -> B -> C загружает рекламный скрипт
        let req_ad = RequestMeta {
            url: "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js".to_string(),
            method: "GET".to_string(),
            source_url: "https://incvideo1.online/embed/42".to_string(),
            resource_type: "script",
            origin: Some("https://incvideo1.online".to_string()),
            is_websocket: false,
        };
        let mut hdrs = HeaderMap::new();
        match interceptor.on_request(&req_ad, &mut hdrs) {
            RequestAction::Respond(resp) => {
                assert_eq!(resp.status, StatusCode::OK);
                assert!(resp.content_type.contains("javascript"));
            }
            other => panic!("ожидали синтетический Noop/Redirect, получили {other:?}"),
        }

        // Запрос с пустым Referer подхватывает active_page_url; рекламный WS жёстко режется
        let req_ws = RequestMeta {
            url: "wss://doubleclick.net/stream".to_string(),
            method: "GET".to_string(),
            source_url: "wss://doubleclick.net/stream".to_string(),
            resource_type: "websocket",
            origin: Some("https://incvideo1.online".to_string()),
            is_websocket: true,
        };
        assert!(matches!(
            interceptor.on_request(&req_ws, &mut hdrs),
            RequestAction::Block
        ));

        // Добавление главного сайта `animejoya.ru` в whitelist пропускает даже вложенные фреймы
        assert!(ab.toggle_whitelist_host("https://animejoya.ru/"));
        assert!(matches!(
            interceptor.on_request(&req_ad, &mut hdrs),
            RequestAction::Allow
        ));
        assert!(!ab.toggle_whitelist_host("animejoya.ru"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interceptor_applies_removeparam_replace_and_html_filter_with_telemetry() {
        let (ab, dir) = test_adblock("extended");
        let ext = Arc::new(ExtendedRulesEngine::from_filter_lists([r#"
$removeparam=/^utm_/i
||v2.plrjs.org/*.xml$xmlhttprequest,replace=/<Ad\b[^>]*>[\s\S]*?<\/Ad>//gi
cinema.test$$script[tag-content="adblockDetect"]
"#]));
        let page_url = Arc::new(RwLock::new(Some("https://cinema.test/watch".to_string())));
        let interceptor = ShieldProxyInterceptor::with_extended_override(ab.clone(), page_url, ext);

        // 1. `$removeparam=` чистит query-параметры
        let req_utm = RequestMeta {
            url: "https://cinema.test/watch?ep=5&utm_source=banner".to_string(),
            method: "GET".to_string(),
            source_url: "https://cinema.test/".to_string(),
            resource_type: "document",
            origin: None,
            is_websocket: false,
        };
        let mut req_hdrs = HeaderMap::new();
        match interceptor.on_request(&req_utm, &mut req_hdrs) {
            RequestAction::RewriteUrl(cleaned) => {
                assert_eq!(cleaned, "https://cinema.test/watch?ep=5");
            }
            other => panic!("ожидали RewriteUrl от $removeparam, получили {other:?}"),
        }

        // 2. `$replace=` для `v2.plrjs.org/*.xml` включает буферизацию и вырезает `<Ad>`
        let req_xml = RequestMeta {
            url: "https://v2.plrjs.org/vast/slot.xml".to_string(),
            method: "GET".to_string(),
            source_url: "https://cinema.test/watch".to_string(),
            resource_type: "xmlhttprequest",
            origin: Some("https://cinema.test".to_string()),
            is_websocket: false,
        };
        let mut xml_hdrs = HeaderMap::new();
        xml_hdrs.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        );
        assert!(matches!(
            interceptor.on_response_headers(&req_xml, StatusCode::OK, &mut xml_hdrs),
            ResponsePlan::BufferAndTransform { .. }
        ));
        let xml_rewrite = interceptor
            .on_response_body(
                &req_xml,
                StatusCode::OK,
                &xml_hdrs,
                br#"<VAST version="3.0"><Ad id="1"><MediaFile/></Ad></VAST>"#,
            )
            .expect("должен вырезать <Ad> через $replace");
        assert_eq!(
            String::from_utf8(xml_rewrite.body).unwrap(),
            r#"<VAST version="3.0"></VAST>"#
        );

        // 3. HTML-фильтрация `$$` чистит inline-скрипт и оставляет полезный скрипт
        let mut html_hdrs = HeaderMap::new();
        html_hdrs.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        assert!(matches!(
            interceptor.on_response_headers(&req_utm, StatusCode::OK, &mut html_hdrs),
            ResponsePlan::BufferAndTransform { .. }
        ));
        let html_rewrite = interceptor
            .on_response_body(
                &req_utm,
                StatusCode::OK,
                &html_hdrs,
                b"<html><script>adblockDetect()</script><script>playMovie()</script></html>",
            )
            .expect("должен вырезать скрипт через HTML-фильтр");
        let cleaned_html = String::from_utf8(html_rewrite.body).unwrap();
        assert!(!cleaned_html.contains("adblockDetect"));
        assert!(cleaned_html.contains("playMovie()"));

        let snap = ab.shield_counters().snapshot();
        assert_eq!(snap.params_stripped, 1);
        assert_eq!(snap.body_replaced, 1);
        assert_eq!(snap.html_filtered, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interceptor_runs_proxy_surgeon_for_youtube_spotify_hls_and_vast() {
        let (ab, dir) = test_adblock("surgeon");
        let page_url = Arc::new(RwLock::new(Some(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
        )));
        let interceptor = ShieldProxyInterceptor::new(ab.clone(), Arc::clone(&page_url));

        // 1. YouTube `/youtubei/v1/player` POST
        let req_yt = RequestMeta {
            url: "https://www.youtube.com/youtubei/v1/player?prettyPrint=false".to_string(),
            method: "POST".to_string(),
            source_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            resource_type: "xmlhttprequest",
            origin: Some("https://www.youtube.com".to_string()),
            is_websocket: false,
        };
        let mut json_hdrs = HeaderMap::new();
        json_hdrs.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        assert_eq!(
            interceptor.on_response_headers(&req_yt, StatusCode::OK, &mut json_hdrs),
            ResponsePlan::BufferAndTransform {
                max_bytes: PROXY_MAX_BUFFER_BYTES
            }
        );
        let yt_rewrite = interceptor
            .on_response_body(
                &req_yt,
                StatusCode::OK,
                &json_hdrs,
                br#"{"videoDetails":{"videoId":"abc"},"adPlacements":[{"a":1}],"playerAds":[{"b":2}]}"#,
            )
            .expect("прокси-хирург должен вырезать рекламу из YouTube player API");
        let yt_text = String::from_utf8(yt_rewrite.body).unwrap();
        assert!(!yt_text.contains("adPlacements"));
        assert!(!yt_text.contains("playerAds"));
        assert!(yt_text.contains("\"videoId\":\"abc\""));

        // 2. Spotify `/storage-resolve/files/audio/interactive/...`
        *page_url.write().unwrap() = Some("https://open.spotify.com/".to_string());
        let req_sp = RequestMeta {
            url: "https://gew4-spclient.spotify.com/storage-resolve/files/audio/interactive/ad1"
                .to_string(),
            method: "GET".to_string(),
            source_url: "https://open.spotify.com/".to_string(),
            resource_type: "xmlhttprequest",
            origin: Some("https://open.spotify.com".to_string()),
            is_websocket: false,
        };
        assert!(matches!(
            interceptor.on_response_headers(&req_sp, StatusCode::OK, &mut json_hdrs),
            ResponsePlan::BufferAndTransform { .. }
        ));
        let sp_rewrite = interceptor
            .on_response_body(
                &req_sp,
                StatusCode::OK,
                &json_hdrs,
                br#"{"result":"CDN","cdnurl":["https://audio-ak.example/ad.mp3"]}"#,
            )
            .expect("прокси-хирург должен подменить рекламный cdnurl на noop-1s.mp4");
        let sp_text = String::from_utf8(sp_rewrite.body).unwrap();
        assert!(sp_text.contains("data:video/mp4;base64,"));

        // 3. HLS `.m3u8`
        *page_url.write().unwrap() = Some("https://cinema.test/watch".to_string());
        let req_hls = RequestMeta {
            url: "https://cdn.cinema.test/live/index.m3u8".to_string(),
            method: "GET".to_string(),
            source_url: "https://cinema.test/watch".to_string(),
            resource_type: "xmlhttprequest",
            origin: Some("https://cinema.test".to_string()),
            is_websocket: false,
        };
        let mut hls_hdrs = HeaderMap::new();
        hls_hdrs.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        assert!(matches!(
            interceptor.on_response_headers(&req_hls, StatusCode::OK, &mut hls_hdrs),
            ResponsePlan::BufferAndTransform { .. }
        ));
        let hls_rewrite = interceptor
            .on_response_body(
                &req_hls,
                StatusCode::OK,
                &hls_hdrs,
                b"#EXTM3U\n#EXTINF:6.0,\nseg1.ts\n#EXT-X-CUE-OUT:15\n#EXTINF:15.0,\nad1.ts\n#EXT-X-CUE-IN\n#EXTINF:6.0,\nseg2.ts\n",
            )
            .expect("прокси-хирург должен вырезать CUE-OUT из HLS");
        let hls_text = String::from_utf8(hls_rewrite.body).unwrap();
        assert!(hls_text.contains("seg1.ts"));
        assert!(hls_text.contains("seg2.ts"));
        assert!(!hls_text.contains("ad1.ts"));

        // 4. VAST XML с content_type_override
        let req_vast = RequestMeta {
            url: "https://ads.cinema.test/player/vast.xml".to_string(),
            method: "GET".to_string(),
            source_url: "https://cinema.test/watch".to_string(),
            resource_type: "xmlhttprequest",
            origin: Some("https://cinema.test".to_string()),
            is_websocket: false,
        };
        let mut vast_hdrs = HeaderMap::new();
        vast_hdrs.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let vast_rewrite = interceptor
            .on_response_body(
                &req_vast,
                StatusCode::OK,
                &vast_hdrs,
                br#"<VAST version="3.0"><Ad id="1"><MediaFile>ad.mp4</MediaFile></Ad></VAST>"#,
            )
            .expect("прокси-хирург должен обнулить VAST XML");
        assert_eq!(
            String::from_utf8(vast_rewrite.body).unwrap(),
            r#"<VAST version="3.0"/>"#
        );
        assert_eq!(
            vast_rewrite.content_type_override.as_deref(),
            Some("application/xml; charset=utf-8")
        );

        let snap = ab.shield_counters().snapshot();
        assert!(snap.yt_ads_pruned >= 2);
        assert_eq!(snap.spotify_ads_skipped, 1);
        assert!(snap.hls_vast_stripped >= 2);

        // 5. Белый список полностью отключает прокси-хирургию
        assert!(ab.toggle_whitelist_host("https://cinema.test/"));
        assert_eq!(
            interceptor.on_response_headers(&req_hls, StatusCode::OK, &mut hls_hdrs),
            ResponsePlan::Stream
        );
        assert!(interceptor
            .on_response_body(
                &req_vast,
                StatusCode::OK,
                &vast_hdrs,
                br#"<VAST version="3.0"><Ad id="1"><MediaFile>ad.mp4</MediaFile></Ad></VAST>"#,
            )
            .is_none());
        assert!(!ab.toggle_whitelist_host("cinema.test"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_starts_reuses_handle_and_shuts_down_cleanly() {
        let (ab, dir) = test_adblock("lifecycle");
        let rt = ShieldProxyRuntime::new(ab);

        assert!(!rt.is_running());
        let args1 = rt.ensure_started().expect("прокси должен запуститься");
        assert!(rt.is_running());
        assert_eq!(args1.len(), 2);
        assert!(args1[0].starts_with("--proxy-server=http://127.0.0.1:"));
        assert!(args1[1].starts_with("--ignore-certificate-errors-spki-list="));

        // Повторный вызов не поднимает второй сокет
        let args2 = rt
            .ensure_started()
            .expect("должен вернуть существующий прокси");
        assert_eq!(args1, args2);
        assert!(rt.stats().is_some());

        rt.shutdown();
        assert!(!rt.is_running());
        assert!(rt.webview2_args().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
