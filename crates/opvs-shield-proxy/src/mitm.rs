use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result};
use http::header::{HeaderName, HeaderValue, CONTENT_RANGE, HOST};
use http::{Request, Response, StatusCode, Uri, Version};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use crate::body::{
    boxed_incoming, collect_body_limited, content_length_hint, decompress_bytes, empty_body,
    full_body, parse_content_encodings, prepare_rewritten_response_headers,
    strip_hop_by_hop_headers, EncodingParse, LimitedBody, ProxyBody,
};
use crate::ca::EphemeralCa;
use crate::classifier::{classify_request, RequestMeta};
use crate::interceptor::{
    ProxyInterceptor, ProxyStats, RequestAction, ResponsePlan, SyntheticResponse,
};
use crate::upstream::{format_host_port, UpstreamClient};

const FIRST_BYTE_PEEK_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_COLLECT_TIMEOUT: Duration = Duration::from_secs(30);
const TLS_RECORD_HANDSHAKE: u8 = 0x16;

/// Разделяемый контекст обработчиков MITM и plain HTTP.
#[derive(Clone)]
pub(crate) struct MitmContext {
    pub ca: Arc<EphemeralCa>,
    pub upstream: UpstreamClient,
    pub interceptor: Arc<dyn ProxyInterceptor>,
    pub stats: Arc<ProxyStats>,
    pub max_buffer_bytes: usize,
}

/// Обёртка над потоком, возвращающая 1 предварительно прочитанный байт (peek для `0x16`)
/// перед чтением остатка исходного потока без лишних аллокаций.
struct PrefixedIo<S> {
    prefix: [u8; 1],
    consumed: bool,
    inner: S,
}

impl<S> PrefixedIo<S> {
    fn new(first_byte: u8, inner: S) -> Self {
        Self {
            prefix: [first_byte],
            consumed: false,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.consumed {
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            buf.put_slice(&self.prefix);
            self.consumed = true;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Обрабатывает туннель после `200 Connection Established`:
/// 1. Читает первый байт (peek): если это не `0x16` (TLS ClientHello), уходит в слепой TCP-туннель.
/// 2. Поднимает TLS с leaf-сертификатом от `EphemeralCa` (ALPN `h2` / `http/1.1`).
/// 3. Обслуживает HTTP/1.1, HTTP/2 и `Upgrade: websocket` внутри туннеля.
pub(crate) async fn handle_mitm_tunnel<S>(
    mut client_stream: S,
    target_host: String,
    target_port: u16,
    proxy_port: u16,
    ctx: MitmContext,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut first = [0u8; 1];
    let n = tokio::select! {
        res = tokio::time::timeout(FIRST_BYTE_PEEK_TIMEOUT, client_stream.read(&mut first)) => {
            res.context("таймаут ожидания первого байта после CONNECT")?
                .context("ошибка чтения первого байта после CONNECT")?
        }
        _ = wait_for_shutdown(&mut shutdown) => return Ok(()),
    };

    if n == 0 {
        return Ok(());
    }

    // Не TLS-протокол поверх CONNECT (например, сырой WS или кастомный TCP) — пробрасываем насквозь.
    if first[0] != TLS_RECORD_HANDSHAKE {
        debug!(
            host = %target_host,
            port = target_port,
            first_byte = format_args!("0x{:02x}", first[0]),
            "opvs-shield-proxy: non-TLS payload inside CONNECT, switching to raw tunnel"
        );
        let mut upstream = ctx.upstream.connect_tcp(&target_host, target_port).await?;
        upstream.write_all(&first).await?;
        tokio::select! {
            res = tokio::io::copy_bidirectional(&mut client_stream, &mut upstream) => {
                let _ = res;
            }
            _ = wait_for_shutdown(&mut shutdown) => {}
        }
        return Ok(());
    }

    let server_cfg = ctx.ca.server_config_for_host(&target_host)?;
    let acceptor = TlsAcceptor::from(server_cfg);
    let prefixed = PrefixedIo::new(first[0], client_stream);

    let tls_stream = tokio::select! {
        res = tokio::time::timeout(TLS_ACCEPT_TIMEOUT, acceptor.accept(prefixed)) => {
            res.with_context(|| format!("таймаут TLS-рукопожатия клиента для {target_host}"))?
                .with_context(|| format!("TLS-рукопожатие клиента не удалось для {target_host}"))?
        }
        _ = wait_for_shutdown(&mut shutdown) => return Ok(()),
    };

    let host_arc = Arc::new(target_host);
    let svc_shutdown = shutdown.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx_req = ctx.clone();
        let host_req = Arc::clone(&host_arc);
        let req_shutdown = svc_shutdown.clone();
        async move {
            let resp = handle_http_request(
                req,
                &host_req,
                target_port,
                true,
                proxy_port,
                &ctx_req,
                req_shutdown,
            )
            .await;
            Ok::<_, Infallible>(resp)
        }
    });

    let builder = auto::Builder::new(TokioExecutor::new());
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls_stream), service);

    tokio::select! {
        res = conn => {
            if let Err(err) = res {
                debug!("opvs-shield-proxy: MITM HTTP connection closed: {err}");
            }
        }
        _ = wait_for_shutdown(&mut shutdown) => {}
    }

    Ok(())
}

/// Единый обработчик HTTP/1.1, HTTP/2 и `Upgrade: websocket` запросов
/// (используется и внутри TLS MITM-туннеля, и для прямых plain HTTP прокси-запросов).
pub(crate) async fn handle_http_request(
    mut req: Request<Incoming>,
    default_host: &str,
    default_port: u16,
    is_tls: bool,
    proxy_port: u16,
    ctx: &MitmContext,
    shutdown: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    let scheme = if is_tls { "https" } else { "http" };
    let full_url = build_full_url(&req, scheme, default_host, default_port);
    let mut meta = classify_request(&full_url, req.method(), req.headers());
    ctx.stats.record_request();

    if meta.is_websocket {
        return handle_websocket_upgrade(
            req,
            meta,
            default_host,
            default_port,
            is_tls,
            proxy_port,
            ctx,
            shutdown,
        )
        .await;
    }

    // 1. Стадия перехвата запроса (блокировка, `$redirect`, `$removeparam`, модификация заголовков)
    let mut effective_url = full_url;
    match ctx.interceptor.on_request(&meta, req.headers_mut()) {
        RequestAction::Allow => {}
        RequestAction::Block => {
            ctx.stats.record_request_blocked();
            return SyntheticResponse::forbidden().into_http_response(meta.origin.as_deref());
        }
        RequestAction::Respond(synth) => {
            ctx.stats.record_request_blocked();
            return synth.into_http_response(meta.origin.as_deref());
        }
        RequestAction::RewriteUrl(new_url) => {
            if new_url.parse::<Uri>().is_ok() {
                effective_url = new_url;
                meta.url = effective_url.clone();
                ctx.stats.record_request_rewritten();
            } else {
                warn!(
                    url = %new_url,
                    "opvs-shield-proxy: RewriteUrl вернул некорректный URI, оставляем исходный"
                );
            }
        }
    }

    let target_uri: Uri = match effective_url.parse() {
        Ok(u) => u,
        Err(_) => {
            return SyntheticResponse::new(
                StatusCode::BAD_REQUEST,
                "text/plain; charset=utf-8",
                "Invalid request URI",
            )
            .into_http_response(meta.origin.as_deref());
        }
    };

    let target_tls = match target_uri.scheme_str().map(|s| s.to_ascii_lowercase()) {
        Some(ref s) if s == "https" => true,
        Some(ref s) if s == "http" => false,
        _ => {
            return SyntheticResponse::new(
                StatusCode::BAD_REQUEST,
                "text/plain; charset=utf-8",
                "Unsupported URI scheme",
            )
            .into_http_response(meta.origin.as_deref());
        }
    };
    let Some(target_auth) = target_uri.authority() else {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Missing URI authority",
        )
        .into_http_response(meta.origin.as_deref());
    };
    let (raw_target_host, target_port) =
        split_authority(target_auth.as_str(), if target_tls { 443 } else { 80 });
    let norm_target_host = crate::ca::normalize_host(&raw_target_host)
        .unwrap_or_else(|| raw_target_host.to_ascii_lowercase());
    if crate::server::is_self_loop(&norm_target_host, target_port, proxy_port) {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Proxy self-loop rejected",
        )
        .into_http_response(meta.origin.as_deref());
    }

    // 2. Подготовка и отправка запроса на upstream
    let is_head_request = req.method() == http::Method::HEAD;
    *req.uri_mut() = target_uri;
    // Сбрасываем версию в HTTP/1.1 — `hyper-rustls` сам поднимет ALPN `h2` на upstream при поддержке.
    *req.version_mut() = Version::HTTP_11;
    strip_hop_by_hop_headers(req.headers_mut());
    // Удаляем `Host`, чтобы `hyper` выставил точный `Host` / `:authority` строго из `req.uri()`.
    req.headers_mut().remove(HOST);

    let out_req = req.map(boxed_incoming);
    let up_resp =
        match tokio::time::timeout(UPSTREAM_REQUEST_TIMEOUT, ctx.upstream.send_http(out_req)).await
        {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => {
                ctx.stats.record_upstream_error();
                if meta.resource_type == "document" || meta.resource_type == "subdocument" {
                    warn!(
                        res_type = meta.resource_type,
                        url = %meta.url,
                        error = %format!("{err:#}"),
                        "opvs-shield-proxy: upstream HTTP error"
                    );
                } else {
                    debug!(
                        url = %meta.url,
                        error = %format!("{err:#}"),
                        "opvs-shield-proxy: upstream HTTP error"
                    );
                }
                return SyntheticResponse::new(
                    StatusCode::BAD_GATEWAY,
                    "text/plain; charset=utf-8",
                    format!("Upstream request failed: {err}"),
                )
                .into_http_response(meta.origin.as_deref());
            }
            Err(_) => {
                ctx.stats.record_upstream_error();
                debug!(url = %meta.url, "opvs-shield-proxy: upstream HTTP timeout");
                return SyntheticResponse::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "text/plain; charset=utf-8",
                    "Upstream request timed out",
                )
                .into_http_response(meta.origin.as_deref());
            }
        };

    // 3. Стадия заголовков ответа (добавление `$csp`, решение о буферизации)
    let (mut parts, body) = up_resp.into_parts();
    strip_hop_by_hop_headers(&mut parts.headers);
    parts.version = Version::HTTP_11;

    let plan = ctx
        .interceptor
        .on_response_headers(&meta, parts.status, &mut parts.headers);

    let bodiless = is_head_request
        || parts.status == StatusCode::NO_CONTENT
        || parts.status == StatusCode::NOT_MODIFIED
        || parts.status == StatusCode::PARTIAL_CONTENT
        || parts.status.is_informational()
        || parts.headers.contains_key(CONTENT_RANGE);

    let ResponsePlan::BufferAndTransform { max_bytes } = plan else {
        return Response::from_parts(parts, boxed_incoming(body));
    };

    if bodiless {
        return Response::from_parts(parts, boxed_incoming(body));
    }

    let limit = max_bytes.min(ctx.max_buffer_bytes).max(1);
    if content_length_hint(&parts.headers).is_some_and(|len| len > limit as u64) {
        return Response::from_parts(parts, boxed_incoming(body));
    }

    let encodings = match parse_content_encodings(&parts.headers) {
        EncodingParse::Encodings(list) => list,
        EncodingParse::Unsupported(_) => {
            return Response::from_parts(parts, boxed_incoming(body));
        }
    };

    // 4. Ограниченная буферизация -> декомпрессия -> трансформация
    let raw_bytes =
        match tokio::time::timeout(BODY_COLLECT_TIMEOUT, collect_body_limited(body, limit)).await {
            Ok(Ok(LimitedBody::Complete(bytes))) => bytes,
            Ok(Ok(LimitedBody::Exceeded(chained))) => {
                return Response::from_parts(parts, chained);
            }
            Ok(Err(err)) => {
                ctx.stats.record_upstream_error();
                if meta.resource_type == "document" || meta.resource_type == "subdocument" {
                    warn!(
                        res_type = meta.resource_type,
                        url = %meta.url,
                        error = %format!("{err:#}"),
                        "opvs-shield-proxy: error reading upstream body"
                    );
                } else {
                    debug!(
                        url = %meta.url,
                        error = %format!("{err:#}"),
                        "opvs-shield-proxy: error reading upstream body"
                    );
                }
                return SyntheticResponse::new(
                    StatusCode::BAD_GATEWAY,
                    "text/plain; charset=utf-8",
                    "Failed to read upstream response body",
                )
                .into_http_response(meta.origin.as_deref());
            }
            Err(_) => {
                ctx.stats.record_upstream_error();
                debug!(url = %meta.url, "opvs-shield-proxy: upstream body read timeout");
                return SyntheticResponse::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "text/plain; charset=utf-8",
                    "Timed out reading upstream response body",
                )
                .into_http_response(meta.origin.as_deref());
            }
        };

    let plain_bytes = match decompress_bytes(&raw_bytes, &encodings, limit) {
        Ok(plain) => plain,
        Err(err) => {
            debug!(url = %meta.url, error = %err, "opvs-shield-proxy: skipping rewrite after decompress failure");
            return Response::from_parts(parts, full_body(raw_bytes));
        }
    };

    match ctx
        .interceptor
        .on_response_body(&meta, parts.status, &parts.headers, &plain_bytes)
    {
        Some(rewrite) => {
            ctx.stats.record_response_transformed();
            prepare_rewritten_response_headers(
                &mut parts.headers,
                rewrite.body.len(),
                rewrite.content_type_override.as_deref(),
            );
            for (name, val) in rewrite.extra_headers {
                parts.headers.append(name, val);
            }
            Response::from_parts(parts, full_body(rewrite.body))
        }
        None => Response::from_parts(parts, full_body(raw_bytes)),
    }
}

/// Пробрасывает HTTP/1.1 `Upgrade: websocket` (`ws://` и `wss://`) после проверки через перехватчик.
#[allow(clippy::too_many_arguments)]
async fn handle_websocket_upgrade(
    mut req: Request<Incoming>,
    mut meta: RequestMeta,
    default_host: &str,
    default_port: u16,
    default_tls: bool,
    proxy_port: u16,
    ctx: &MitmContext,
    shutdown: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    let (mut up_host, mut up_port, mut up_tls, mut up_path_and_query) =
        resolve_ws_target(&req, default_host, default_port, default_tls);

    match ctx.interceptor.on_request(&meta, req.headers_mut()) {
        RequestAction::Allow => {}
        RequestAction::Block => {
            ctx.stats.record_websocket_blocked();
            return SyntheticResponse::forbidden().into_http_response(meta.origin.as_deref());
        }
        RequestAction::Respond(synth) => {
            ctx.stats.record_websocket_blocked();
            return synth.into_http_response(meta.origin.as_deref());
        }
        RequestAction::RewriteUrl(new_url) => {
            if let Ok(parsed) = new_url.parse::<Uri>() {
                let scheme_ok = parsed.scheme_str().is_none_or(|s| {
                    matches!(
                        s.to_ascii_lowercase().as_str(),
                        "http" | "https" | "ws" | "wss"
                    )
                });
                if scheme_ok {
                    if let Some(s) = parsed.scheme_str() {
                        up_tls = matches!(s.to_ascii_lowercase().as_str(), "https" | "wss");
                    }
                    if let Some(auth) = parsed.authority() {
                        let def_p = if up_tls { 443 } else { 80 };
                        let (h, p) = split_authority(auth.as_str(), def_p);
                        up_host = h;
                        up_port = p;
                    }
                    if let Some(pq) = parsed.path_and_query() {
                        up_path_and_query = pq.as_str().to_string();
                    }
                    meta.url = new_url;
                    ctx.stats.record_request_rewritten();
                }
            }
        }
    }

    let norm_ws_host =
        crate::ca::normalize_host(&up_host).unwrap_or_else(|| up_host.to_ascii_lowercase());
    if crate::server::is_self_loop(&norm_ws_host, up_port, proxy_port) {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Proxy WebSocket self-loop rejected",
        )
        .into_http_response(meta.origin.as_deref());
    }

    let client_upgrade = hyper::upgrade::on(&mut req);

    // Собираем HTTP/1.1 Upgrade-запрос для upstream, сохраняя Connection/Upgrade/Sec-WebSocket-*.
    let host_header = format_host_header(&up_host, up_port, up_tls);
    let mut up_req_builder = Request::builder()
        .method(req.method().clone())
        .uri(&up_path_and_query)
        .version(Version::HTTP_11);

    for (name, value) in req.headers() {
        if name == HOST
            || name.as_str().eq_ignore_ascii_case("proxy-connection")
            || name.as_str().eq_ignore_ascii_case("proxy-authorization")
        {
            continue;
        }
        up_req_builder = up_req_builder.header(name, value);
    }
    if let Ok(hv) = HeaderValue::from_str(&host_header) {
        up_req_builder = up_req_builder.header(HOST, hv);
    }

    let up_req = match up_req_builder.body(empty_body()) {
        Ok(r) => r,
        Err(err) => {
            ctx.stats.record_upstream_error();
            return SyntheticResponse::new(
                StatusCode::BAD_GATEWAY,
                "text/plain; charset=utf-8",
                format!("Failed to build upstream WebSocket request: {err}"),
            )
            .into_http_response(meta.origin.as_deref());
        }
    };

    let result = if up_tls {
        match ctx.upstream.connect_tls_http1(&up_host, up_port).await {
            Ok(tls) => {
                drive_ws_handshake(
                    tls,
                    up_req,
                    client_upgrade,
                    Arc::clone(&ctx.stats),
                    shutdown,
                )
                .await
            }
            Err(err) => Err(err),
        }
    } else {
        match ctx.upstream.connect_tcp(&up_host, up_port).await {
            Ok(tcp) => {
                drive_ws_handshake(
                    tcp,
                    up_req,
                    client_upgrade,
                    Arc::clone(&ctx.stats),
                    shutdown,
                )
                .await
            }
            Err(err) => Err(err),
        }
    };

    match result {
        Ok(resp) => resp,
        Err(err) => {
            ctx.stats.record_upstream_error();
            debug!(url = %meta.url, error = %err, "opvs-shield-proxy: WebSocket upstream failed");
            SyntheticResponse::new(
                StatusCode::BAD_GATEWAY,
                "text/plain; charset=utf-8",
                format!("Upstream WebSocket failed: {err}"),
            )
            .into_http_response(meta.origin.as_deref())
        }
    }
}

async fn drive_ws_handshake<S>(
    upstream_stream: S,
    up_req: Request<ProxyBody>,
    client_upgrade: hyper::upgrade::OnUpgrade,
    stats: Arc<ProxyStats>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Response<ProxyBody>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(upstream_stream))
        .await
        .context("ошибка HTTP/1.1 handshake для upstream WebSocket")?;

    let mut conn_shutdown = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {
            res = conn.with_upgrades() => {
                if let Err(err) = res {
                    debug!("opvs-shield-proxy: upstream WebSocket connection closed: {err}");
                }
            }
            _ = wait_for_shutdown(&mut conn_shutdown) => {}
        }
    });

    let mut up_resp = sender
        .send_request(up_req)
        .await
        .context("ошибка отправки Upgrade-запроса на upstream WebSocket")?;

    up_resp
        .headers_mut()
        .remove(HeaderName::from_static("alt-svc"));

    if up_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        stats.record_websocket_proxied();
        let upstream_upgrade = hyper::upgrade::on(&mut up_resp);
        tokio::spawn(async move {
            tokio::select! {
                _ = async {
                    match tokio::try_join!(client_upgrade, upstream_upgrade) {
                        Ok((client_upgraded, upstream_upgraded)) => {
                            let mut c = TokioIo::new(client_upgraded);
                            let mut u = TokioIo::new(upstream_upgraded);
                            let _ = tokio::io::copy_bidirectional(&mut c, &mut u).await;
                        }
                        Err(err) => {
                            debug!("opvs-shield-proxy: WebSocket upgrade tunnel error: {err}");
                        }
                    }
                } => {}
                _ = wait_for_shutdown(&mut shutdown) => {}
            }
        });
    }

    Ok(up_resp.map(boxed_incoming))
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.changed().await;
}

/// Извлекает целевой `(host, port, tls, path_and_query)` для `Upgrade: websocket`
/// с приоритетом URI authority -> заголовок `Host` -> параметры `CONNECT`.
fn resolve_ws_target<B>(
    req: &Request<B>,
    default_host: &str,
    default_port: u16,
    default_tls: bool,
) -> (String, u16, bool, String) {
    let uri = req.uri();
    let (up_tls, fallback_port) = match uri.scheme_str() {
        Some(s) => {
            let tls = matches!(s.to_ascii_lowercase().as_str(), "https" | "wss");
            (tls, if tls { 443 } else { 80 })
        }
        None => (default_tls, default_port),
    };

    let authority = uri.authority().map(|a| a.as_str()).or_else(|| {
        req.headers()
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });

    let (up_host, up_port) = match authority {
        Some(auth) => {
            let (h, p) = split_authority(auth, fallback_port);
            if h.is_empty() {
                (default_host.to_string(), fallback_port)
            } else {
                (h, p)
            }
        }
        None => (default_host.to_string(), fallback_port),
    };

    let up_path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    (up_host, up_port, up_tls, up_path_and_query)
}

/// Восстанавливает полный URL (`scheme://authority/path?query`) из HTTP/1.1 или HTTP/2 запроса.
pub(crate) fn build_full_url<B>(
    req: &Request<B>,
    default_scheme: &str,
    default_host: &str,
    default_port: u16,
) -> String {
    let uri = req.uri();
    let scheme = uri.scheme_str().unwrap_or(default_scheme);
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");

    let authority = uri
        .authority()
        .map(|a| a.as_str().to_string())
        .or_else(|| {
            req.headers()
                .get(HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| format_host_header(default_host, default_port, scheme == "https"));

    format!("{scheme}://{authority}{path_and_query}")
}

fn format_host_header(host: &str, port: u16, is_tls: bool) -> String {
    let is_default_port = (is_tls && port == 443) || (!is_tls && port == 80);
    if is_default_port {
        if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        }
    } else {
        format_host_port(host, port)
    }
}

/// Разбирает authority (`host:port`, `[::1]:443`, `example.com`) на `(host, port)`.
pub(crate) fn split_authority(authority: &str, default_port: u16) -> (String, u16) {
    let trimmed = authority.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = rest[..end].to_string();
            let port = rest[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(default_port);
            return (host, port);
        }
    }
    if let Some((h, p_str)) = trimmed.rsplit_once(':') {
        if !h.contains(':') {
            if let Ok(port) = p_str.parse::<u16>() {
                return (h.to_string(), port);
            }
        }
    }
    (trimmed.to_string(), default_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_full_url_handles_relative_h1_h2_and_custom_ports() {
        let req_h1 = Request::builder()
            .uri("/youtubei/v1/player?prettyPrint=false")
            .header(HOST, "www.youtube.com")
            .body(())
            .unwrap();
        assert_eq!(
            build_full_url(&req_h1, "https", "www.youtube.com", 443),
            "https://www.youtube.com/youtubei/v1/player?prettyPrint=false"
        );

        let req_port = Request::builder().uri("/api/test").body(()).unwrap();
        assert_eq!(
            build_full_url(&req_port, "https", "127.0.0.1", 8443),
            "https://127.0.0.1:8443/api/test"
        );

        let req_abs = Request::builder()
            .uri("http://example.org:8080/page?a=1")
            .body(())
            .unwrap();
        assert_eq!(
            build_full_url(&req_abs, "http", "fallback.local", 80),
            "http://example.org:8080/page?a=1"
        );
    }

    #[test]
    fn split_authority_parses_ipv4_ipv6_and_domains() {
        assert_eq!(
            split_authority("example.com:443", 443),
            ("example.com".to_string(), 443)
        );
        assert_eq!(
            split_authority("example.com", 443),
            ("example.com".to_string(), 443)
        );
        assert_eq!(
            split_authority("[::1]:8443", 443),
            ("::1".to_string(), 8443)
        );
        assert_eq!(split_authority("[::1]", 443), ("::1".to_string(), 443));
    }

    #[tokio::test]
    async fn prefixed_io_replays_first_byte_before_inner_stream() {
        let (mut writer, reader) = tokio::io::duplex(64);
        writer.write_all(b"ello").await.unwrap();
        drop(writer);

        let mut prefixed = PrefixedIo::new(b'h', reader);
        let mut out = String::new();
        prefixed.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "hello");
    }

    #[test]
    fn resolve_ws_target_uses_host_header_and_uri_scheme() {
        let req_host = Request::builder()
            .uri("/socket?token=1")
            .header(HOST, "ws.cinema.test:8443")
            .body(())
            .unwrap();
        assert_eq!(
            resolve_ws_target(&req_host, "fallback.local", 443, true),
            (
                "ws.cinema.test".to_string(),
                8443,
                true,
                "/socket?token=1".to_string()
            )
        );

        let req_wss = Request::builder()
            .uri("wss://stream.cinema.test/live")
            .body(())
            .unwrap();
        assert_eq!(
            resolve_ws_target(&req_wss, "fallback.local", 80, false),
            (
                "stream.cinema.test".to_string(),
                443,
                true,
                "/live".to_string()
            )
        );

        let req_rel = Request::builder().uri("/chat").body(()).unwrap();
        assert_eq!(
            resolve_ws_target(&req_rel, "chat.cinema.test", 9000, false),
            (
                "chat.cinema.test".to_string(),
                9000,
                false,
                "/chat".to_string()
            )
        );
    }
}
