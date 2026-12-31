use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_CREDENTIALS,
    ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, VARY,
};
use http::{HeaderMap, Response, StatusCode};

use crate::body::{empty_body, full_body, ProxyBody};
use crate::classifier::RequestMeta;

/// Синтетический HTTP-ответ, возвращаемый клиенту без похода на upstream
/// (например, `$redirect=`, безопасный `200 OK` Noop или `204 No Content`).
#[derive(Debug, Clone)]
pub struct SyntheticResponse {
    pub status: StatusCode,
    pub content_type: String,
    pub body: Bytes,
    pub extra_headers: Vec<(HeaderName, HeaderValue)>,
}

impl SyntheticResponse {
    pub fn new(
        status: StatusCode,
        content_type: impl Into<String>,
        body: impl Into<Bytes>,
    ) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            body: body.into(),
            extra_headers: Vec::new(),
        }
    }

    pub fn ok(content_type: impl Into<String>, body: impl Into<Bytes>) -> Self {
        Self::new(StatusCode::OK, content_type, body)
    }

    pub fn no_content() -> Self {
        Self::new(
            StatusCode::NO_CONTENT,
            "text/plain; charset=utf-8",
            Bytes::new(),
        )
    }

    pub fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "text/plain; charset=utf-8",
            Bytes::new(),
        )
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.extra_headers.push((name, value));
        self
    }

    /// Преобразует синтетический ответ в `http::Response<ProxyBody>` с корректным CORS
    /// под входящий `Origin` (чтобы кросс-доменные `fetch`/`XHR` во вложенных iframe не падали).
    pub fn into_http_response(self, origin: Option<&str>) -> Response<ProxyBody> {
        let is_bodiless = self.status == StatusCode::NO_CONTENT
            || self.status == StatusCode::NOT_MODIFIED
            || self.status.is_informational();

        let body_len = if is_bodiless { 0 } else { self.body.len() };
        let body = if is_bodiless || self.body.is_empty() {
            empty_body()
        } else {
            full_body(self.body)
        };

        let mut resp = Response::new(body);
        *resp.status_mut() = self.status;

        let headers = resp.headers_mut();
        if let Ok(ct) = HeaderValue::from_str(&self.content_type) {
            headers.insert(CONTENT_TYPE, ct);
        }
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));

        if !is_bodiless {
            if let Ok(len_val) = HeaderValue::from_str(&body_len.to_string()) {
                headers.insert(CONTENT_LENGTH, len_val);
            }
        }

        let ct_low = self.content_type.to_ascii_lowercase();
        if ct_low.starts_with("audio/") || ct_low.starts_with("video/") {
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("none"));
        }

        let clean_origin = origin.map(str::trim).filter(|o| {
            !o.is_empty() && !o.eq_ignore_ascii_case("null") && !o.contains(['\r', '\n'])
        });

        match clean_origin.and_then(|o| HeaderValue::from_str(o).ok()) {
            Some(orig_val) => {
                headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, orig_val);
                headers.insert(
                    ACCESS_CONTROL_ALLOW_CREDENTIALS,
                    HeaderValue::from_static("true"),
                );
                headers.insert(VARY, HeaderValue::from_static("Origin"));
            }
            None => {
                headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
            }
        }

        for (name, val) in self.extra_headers {
            headers.append(name, val);
        }

        resp
    }
}

/// Решение перехватчика на стадии входящего запроса (до отправки на upstream).
#[derive(Debug, Clone)]
pub enum RequestAction {
    /// Пропустить запрос дальше к upstream.
    Allow,
    /// Переписать целевой URL запроса (например, после применения `$removeparam=`).
    RewriteUrl(String),
    /// Завершить запрос локальным синтетическим ответом (`$redirect=`, безопасный Noop и т.д.).
    Respond(SyntheticResponse),
    /// Жёстко заблокировать запрос (`403 Forbidden`, для WebSocket — отказ в Upgrade).
    Block,
}

/// Решение перехватчика после получения заголовков ответа от upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsePlan {
    /// Zero-buffering: стримить тело ответа клиенту напрямую без копирования в RAM.
    Stream,
    /// Буферизовать тело ответа (не более `max_bytes`), распаковать и передать в `on_response_body`.
    /// Если реальный размер превысит `max_bytes`, прокси бесшовно перейдёт в стриминг оригинала.
    BufferAndTransform { max_bytes: usize },
}

/// Результат трансформации разжатого тела ответа (`$replace=`, HTML-фильтрация, хирургия API/HLS/VAST).
#[derive(Debug, Clone)]
pub struct ResponseRewrite {
    pub body: Vec<u8>,
    pub content_type_override: Option<String>,
    pub extra_headers: Vec<(HeaderName, HeaderValue)>,
}

impl ResponseRewrite {
    pub fn new(body: Vec<u8>) -> Self {
        Self {
            body,
            content_type_override: None,
            extra_headers: Vec::new(),
        }
    }

    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type_override = Some(content_type.into());
        self
    }
}

/// Главный контракт расширения локального MITM-прокси.
///
/// Все методы синхронны и вызываются на горячем пути — тяжёлых блокирующих операций
/// (сетевые запросы, дисковый I/O) внутри реализаций быть не должно.
pub trait ProxyInterceptor: Send + Sync + 'static {
    /// Вызывается перед отправкой запроса на upstream (включая `Upgrade: websocket`).
    fn on_request(&self, _req: &RequestMeta, _headers: &mut HeaderMap) -> RequestAction {
        RequestAction::Allow
    }

    /// Вызывается после получения заголовков ответа от upstream.
    /// Здесь можно модифицировать заголовки (например, дописать `$csp=`) без буферизации тела
    /// и решить, нужно ли буферизовать тело для трансформации.
    fn on_response_headers(
        &self,
        _req: &RequestMeta,
        _status: StatusCode,
        _headers: &mut HeaderMap,
    ) -> ResponsePlan {
        ResponsePlan::Stream
    }

    /// Вызывается только если `on_response_headers` вернул `ResponsePlan::BufferAndTransform`.
    /// `body` уже декомпрессирован (`gzip`/`deflate`/`br`/`zstd`).
    /// Возврат `None` отправляет оригинальное (нераспакованное) тело без изменений.
    fn on_response_body(
        &self,
        _req: &RequestMeta,
        _status: StatusCode,
        _headers: &HeaderMap,
        _body: &[u8],
    ) -> Option<ResponseRewrite> {
        None
    }
}

/// Базовый пустой перехватчик — пропускает весь трафик без изменений.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopInterceptor;

impl ProxyInterceptor for NoopInterceptor {}

/// Снимок телеметрии работы прокси.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProxyStatsSnapshot {
    pub connect_total: u64,
    pub connect_passthrough: u64,
    pub connect_mitm: u64,
    pub requests_total: u64,
    pub requests_blocked: u64,
    pub requests_rewritten: u64,
    pub responses_transformed: u64,
    pub websockets_proxied: u64,
    pub websockets_blocked: u64,
    pub upstream_errors: u64,
}

/// Потокобезопасные атомарные счётчики прокси.
#[derive(Debug, Default)]
pub struct ProxyStats {
    connect_total: AtomicU64,
    connect_passthrough: AtomicU64,
    connect_mitm: AtomicU64,
    requests_total: AtomicU64,
    requests_blocked: AtomicU64,
    requests_rewritten: AtomicU64,
    responses_transformed: AtomicU64,
    websockets_proxied: AtomicU64,
    websockets_blocked: AtomicU64,
    upstream_errors: AtomicU64,
}

impl ProxyStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_connect_passthrough(&self) {
        self.connect_total.fetch_add(1, Ordering::Relaxed);
        self.connect_passthrough.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_connect_mitm(&self) {
        self.connect_total.fetch_add(1, Ordering::Relaxed);
        self.connect_mitm.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_request(&self) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_request_blocked(&self) {
        self.requests_blocked.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_request_rewritten(&self) {
        self.requests_rewritten.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_response_transformed(&self) {
        self.responses_transformed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_websocket_proxied(&self) {
        self.websockets_proxied.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_websocket_blocked(&self) {
        self.websockets_blocked.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_upstream_error(&self) {
        self.upstream_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> ProxyStatsSnapshot {
        ProxyStatsSnapshot {
            connect_total: self.connect_total.load(Ordering::Relaxed),
            connect_passthrough: self.connect_passthrough.load(Ordering::Relaxed),
            connect_mitm: self.connect_mitm.load(Ordering::Relaxed),
            requests_total: self.requests_total.load(Ordering::Relaxed),
            requests_blocked: self.requests_blocked.load(Ordering::Relaxed),
            requests_rewritten: self.requests_rewritten.load(Ordering::Relaxed),
            responses_transformed: self.responses_transformed.load(Ordering::Relaxed),
            websockets_proxied: self.websockets_proxied.load(Ordering::Relaxed),
            websockets_blocked: self.websockets_blocked.load(Ordering::Relaxed),
            upstream_errors: self.upstream_errors.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_response_sets_cors_for_origin_and_wildcard_fallback() {
        let with_origin = SyntheticResponse::ok("application/json; charset=utf-8", "{}")
            .into_http_response(Some("https://open.spotify.com"));

        assert_eq!(with_origin.status(), StatusCode::OK);
        assert_eq!(with_origin.headers().get(CONTENT_LENGTH).unwrap(), "2");
        assert_eq!(
            with_origin
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://open.spotify.com"
        );
        assert_eq!(
            with_origin
                .headers()
                .get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .unwrap(),
            "true"
        );
        assert_eq!(with_origin.headers().get(VARY).unwrap(), "Origin");

        let media = SyntheticResponse::ok("video/mp4", vec![0u8; 16]).into_http_response(None);
        assert_eq!(media.headers().get(ACCEPT_RANGES).unwrap(), "none");
        assert_eq!(
            media.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
            "*"
        );
        assert!(media
            .headers()
            .get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .is_none());

        let no_content = SyntheticResponse::no_content().into_http_response(None);
        assert_eq!(no_content.status(), StatusCode::NO_CONTENT);
        assert!(no_content.headers().get(CONTENT_LENGTH).is_none());
    }

    #[test]
    fn stats_record_and_snapshot_all_counters() {
        let stats = ProxyStats::new();
        stats.record_connect_passthrough();
        stats.record_connect_mitm();
        stats.record_request();
        stats.record_request_blocked();
        stats.record_request_rewritten();
        stats.record_response_transformed();
        stats.record_websocket_proxied();
        stats.record_websocket_blocked();
        stats.record_upstream_error();

        let snap = stats.snapshot();
        assert_eq!(snap.connect_total, 2);
        assert_eq!(snap.connect_passthrough, 1);
        assert_eq!(snap.connect_mitm, 1);
        assert_eq!(snap.requests_total, 1);
        assert_eq!(snap.requests_blocked, 1);
        assert_eq!(snap.requests_rewritten, 1);
        assert_eq!(snap.responses_transformed, 1);
        assert_eq!(snap.websockets_proxied, 1);
        assert_eq!(snap.websockets_blocked, 1);
        assert_eq!(snap.upstream_errors, 1);
    }
}
