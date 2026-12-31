pub mod body;
pub mod ca;
pub mod classifier;
pub mod interceptor;
mod mitm;
pub mod passthrough;
pub mod rules;
mod server;
pub mod upstream;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rustls_pki_types::CertificateDer;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use body::DEFAULT_MAX_BUFFER_BYTES;
pub use ca::EphemeralCa;
pub use classifier::RequestMeta;
pub use interceptor::{
    NoopInterceptor, ProxyInterceptor, ProxyStats, ProxyStatsSnapshot, RequestAction, ResponsePlan,
    ResponseRewrite, SyntheticResponse,
};
pub use passthrough::{PassthroughPolicy, PassthroughReason};
pub use rules::{BodyTransformResult, ExtendedRulesEngine, ExtendedRulesStats};

use mitm::MitmContext;
use server::{spawn_proxy_server, ServerState};
use upstream::UpstreamClient;

const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Единый `ring`-провайдер для `rustls` (осознанно без `aws-lc-sys`, чтобы не требовать
/// CMake/NASM при сборке на Windows MSVC).
#[allow(deprecated)]
pub(crate) fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Конфигурация локального TLS MITM-прокси `opvs-shield-proxy`.
pub struct ProxyConfig {
    pub bind_addr: SocketAddr,
    pub max_buffer_bytes: usize,
    pub passthrough: Arc<PassthroughPolicy>,
    pub extra_upstream_roots: Vec<CertificateDer<'static>>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
            passthrough: Arc::new(PassthroughPolicy::new()),
            extra_upstream_roots: Vec::new(),
        }
    }
}

impl ProxyConfig {
    pub fn with_bind_addr(mut self, bind_addr: SocketAddr) -> Self {
        self.bind_addr = bind_addr;
        self
    }

    pub fn with_max_buffer_bytes(mut self, max_buffer_bytes: usize) -> Self {
        self.max_buffer_bytes = max_buffer_bytes.max(1024);
        self
    }

    pub fn with_passthrough(mut self, passthrough: Arc<PassthroughPolicy>) -> Self {
        self.passthrough = passthrough;
        self
    }

    pub fn with_extra_upstream_root(mut self, cert: CertificateDer<'static>) -> Self {
        self.extra_upstream_roots.push(cert);
        self
    }
}

/// Точка входа для запуска локального TLS MITM-прокси.
pub struct ProxyServer;

impl ProxyServer {
    /// Запускает прокси на текущем Tokio runtime и возвращает `ProxyHandle`
    /// с назначенным портом, эфемерными SPKI-пинами и управлением остановкой.
    pub async fn start(
        config: ProxyConfig,
        interceptor: Arc<dyn ProxyInterceptor>,
    ) -> Result<ProxyHandle> {
        let ca = Arc::new(EphemeralCa::generate()?);
        let upstream = UpstreamClient::new(&config.extra_upstream_roots)?;
        let stats = Arc::new(ProxyStats::new());

        let state = ServerState {
            mitm: MitmContext {
                ca: Arc::clone(&ca),
                upstream,
                interceptor,
                stats: Arc::clone(&stats),
                max_buffer_bytes: config.max_buffer_bytes,
            },
            passthrough: Arc::clone(&config.passthrough),
            proxy_port: 0,
        };

        let running = spawn_proxy_server(config.bind_addr, state).await?;

        Ok(ProxyHandle {
            local_addr: running.local_addr,
            ca,
            passthrough: config.passthrough,
            stats,
            shutdown_tx: running.shutdown_tx,
            join_handle: Mutex::new(Some(running.join_handle)),
        })
    }
}

/// Дескриптор запущенного прокси-сервера.
/// При `Drop` автоматически подаёт сигнал остановки слушателю и активным туннелям.
pub struct ProxyHandle {
    local_addr: SocketAddr,
    ca: Arc<EphemeralCa>,
    passthrough: Arc<PassthroughPolicy>,
    stats: Arc<ProxyStats>,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl ProxyHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// URL вида `http://127.0.0.1:<port>` для `--proxy-server`.
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Значение `<CA_SPKI>,<LEAF_SPKI>` для флага `--ignore-certificate-errors-spki-list`.
    pub fn spki_list_arg_value(&self) -> String {
        self.ca.spki_list_arg_value()
    }

    /// Готовые аргументы командной строки Chromium/WebView2 без установки CA в систему.
    pub fn webview2_proxy_args(&self) -> Vec<String> {
        vec![
            format!("--proxy-server={}", self.proxy_url()),
            format!(
                "--ignore-certificate-errors-spki-list={}",
                self.spki_list_arg_value()
            ),
        ]
    }

    pub fn ca(&self) -> &Arc<EphemeralCa> {
        &self.ca
    }

    pub fn passthrough(&self) -> &Arc<PassthroughPolicy> {
        &self.passthrough
    }

    pub fn stats(&self) -> ProxyStatsSnapshot {
        self.stats.snapshot()
    }

    /// Подаёт неблокирующий сигнал остановки.
    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Корректно останавливает accept-loop прокси и дожидается завершения фоновой задачи.
    pub async fn shutdown(self) {
        self.signal_shutdown();
        let handle = self
            .join_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut jh) = handle {
            if tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, &mut jh)
                .await
                .is_err()
            {
                jh.abort();
            }
        }
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::io::Write;

    use bytes::Bytes;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use http::header::{
        HeaderName, HeaderValue, ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_ORIGIN,
        CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, UPGRADE,
    };
    use http::{Request, Response, StatusCode};
    use http_body_util::BodyExt;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto;
    use rustls::{ClientConfig, RootCertStore};
    use rustls_pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::*;
    use crate::body::{empty_body, full_body, ProxyBody};

    async fn open_connect_tunnel(proxy_addr: SocketAddr, authority: &str) -> TcpStream {
        let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
        let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
        tcp.write_all(req.as_bytes()).await.unwrap();

        let mut head = Vec::with_capacity(128);
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = tcp.read(&mut b).await.unwrap();
            assert!(n > 0, "прокси закрыл сокет до завершения ответа CONNECT");
            head.push(b[0]);
            assert!(head.len() < 4096);
        }
        let head_str = String::from_utf8_lossy(&head);
        assert!(
            head_str.starts_with("HTTP/1.1 200"),
            "ожидали 200 Connection Established, получили: {head_str}"
        );
        tcp
    }

    fn make_tls_client(root: &CertificateDer<'static>, alpn: &[&[u8]]) -> TlsConnector {
        let mut roots = RootCertStore::empty();
        roots.add(root.clone()).unwrap();
        let mut cfg = ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        TlsConnector::from(Arc::new(cfg))
    }

    async fn spawn_test_https_origin() -> (SocketAddr, Arc<EphemeralCa>, JoinHandle<()>) {
        let origin_ca = Arc::new(EphemeralCa::generate().unwrap());
        let server_cfg = origin_ca.server_config_for_host("127.0.0.1").unwrap();
        let acceptor = TlsAcceptor::from(server_cfg);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let service = service_fn(|req: Request<Incoming>| async move {
                        let path = req.uri().path();
                        let query = req.uri().query().unwrap_or("");
                        let resp = match path {
                            "/api/feed" => {
                                let raw = br#"{"items":["ok","AD_SLOT"]}"#;
                                let mut gz = GzEncoder::new(Vec::new(), Compression::default());
                                gz.write_all(raw).unwrap();
                                let gz_bytes = gz.finish().unwrap();

                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                                    .header(CONTENT_ENCODING, "gzip")
                                    .header(HeaderName::from_static("alt-svc"), "h3=\":443\"")
                                    .body(full_body(gz_bytes))
                                    .unwrap()
                            }
                            "/strip" => Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(full_body(format!("query={query}")))
                                .unwrap(),
                            _ => Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(full_body("origin-ok"))
                                .unwrap(),
                        };
                        Ok::<_, Infallible>(resp)
                    });

                    let _ = auto::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                });
            }
        });

        (addr, origin_ca, task)
    }

    struct TestShieldInterceptor;

    impl ProxyInterceptor for TestShieldInterceptor {
        fn on_request(&self, req: &RequestMeta, _headers: &mut http::HeaderMap) -> RequestAction {
            if req.url.contains("/blocked.js") {
                return RequestAction::Respond(SyntheticResponse::ok(
                    "application/javascript; charset=utf-8",
                    "/*noop*/",
                ));
            }
            if req.url.contains("/ws/ads") {
                return RequestAction::Block;
            }
            if req.url.contains("/strip?") && req.url.contains("utm_source=ads&") {
                return RequestAction::RewriteUrl(req.url.replace("utm_source=ads&", ""));
            }
            RequestAction::Allow
        }

        fn on_response_headers(
            &self,
            req: &RequestMeta,
            status: StatusCode,
            headers: &mut http::HeaderMap,
        ) -> ResponsePlan {
            if status == StatusCode::OK && req.url.contains("/api/feed") {
                headers.insert(
                    HeaderName::from_static("content-security-policy"),
                    HeaderValue::from_static("script-src 'self'"),
                );
                return ResponsePlan::BufferAndTransform {
                    max_bytes: 1024 * 1024,
                };
            }
            ResponsePlan::Stream
        }

        fn on_response_body(
            &self,
            req: &RequestMeta,
            _status: StatusCode,
            _headers: &http::HeaderMap,
            body: &[u8],
        ) -> Option<ResponseRewrite> {
            if !req.url.contains("/api/feed") {
                return None;
            }
            let text = std::str::from_utf8(body).ok()?;
            if !text.contains(",\"AD_SLOT\"") {
                return None;
            }
            let cleaned = text.replace(",\"AD_SLOT\"", "");
            Some(ResponseRewrite::new(cleaned.into_bytes()))
        }
    }

    #[tokio::test]
    async fn mitm_http1_and_http2_rewrite_gzip_strip_alt_svc_and_serve_cors_noop() {
        let (origin_addr, origin_ca, origin_task) = spawn_test_https_origin().await;

        let cfg = ProxyConfig::default()
            .with_passthrough(Arc::new(PassthroughPolicy::empty()))
            .with_extra_upstream_root(origin_ca.ca_cert_der().clone());
        let proxy = ProxyServer::start(cfg, Arc::new(TestShieldInterceptor))
            .await
            .unwrap();

        let args = proxy.webview2_proxy_args();
        assert_eq!(args.len(), 2);
        assert!(args[0].starts_with("--proxy-server=http://127.0.0.1:"));
        assert!(args[1].starts_with("--ignore-certificate-errors-spki-list="));

        // 1. Проверка HTTP/1.1 внутри TLS MITM: gzip rewrite + CSP + RewriteUrl + synthetic CORS
        let tunnel_h1 = open_connect_tunnel(proxy.local_addr(), &origin_addr.to_string()).await;
        let tls_h1 = make_tls_client(proxy.ca().ca_cert_der(), &[b"http/1.1"])
            .connect(ServerName::try_from("127.0.0.1").unwrap(), tunnel_h1)
            .await
            .unwrap();

        let (mut sender_h1, conn_h1) = hyper::client::conn::http1::handshake(TokioIo::new(tls_h1))
            .await
            .unwrap();
        let h1_driver = tokio::spawn(async move {
            let _ = conn_h1.await;
        });

        let feed_req = Request::builder()
            .uri("/api/feed")
            .header(HOST, origin_addr.to_string())
            .body(empty_body())
            .unwrap();
        let feed_resp = sender_h1.send_request(feed_req).await.unwrap();
        assert_eq!(feed_resp.status(), StatusCode::OK);
        assert!(feed_resp.headers().get(CONTENT_ENCODING).is_none());
        assert!(feed_resp.headers().get("alt-svc").is_none());
        assert_eq!(
            feed_resp.headers().get("content-security-policy").unwrap(),
            "script-src 'self'"
        );
        let expected_json = r#"{"items":["ok"]}"#;
        assert_eq!(
            feed_resp.headers().get(CONTENT_LENGTH).unwrap(),
            &expected_json.len().to_string()
        );
        let feed_bytes = feed_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(feed_bytes, Bytes::from_static(expected_json.as_bytes()));

        let blk_req = Request::builder()
            .uri("/blocked.js")
            .header(HOST, origin_addr.to_string())
            .header(ORIGIN, "https://app.opvs.test")
            .body(empty_body())
            .unwrap();
        let blk_resp = sender_h1.send_request(blk_req).await.unwrap();
        assert_eq!(blk_resp.status(), StatusCode::OK);
        assert_eq!(
            blk_resp.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
            "https://app.opvs.test"
        );
        assert_eq!(
            blk_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .unwrap(),
            "true"
        );
        let blk_bytes = blk_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(blk_bytes, Bytes::from_static(b"/*noop*/"));

        let strip_req = Request::builder()
            .uri("/strip?utm_source=ads&id=42")
            .header(HOST, origin_addr.to_string())
            .body(empty_body())
            .unwrap();
        let strip_resp = sender_h1.send_request(strip_req).await.unwrap();
        let strip_bytes = strip_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(strip_bytes, Bytes::from_static(b"query=id=42"));

        drop(sender_h1);
        let _ = h1_driver.await;

        // 2. Проверка HTTP/2 (ALPN h2) внутри TLS MITM
        let tunnel_h2 = open_connect_tunnel(proxy.local_addr(), &origin_addr.to_string()).await;
        let tls_h2 = make_tls_client(proxy.ca().ca_cert_der(), &[b"h2"])
            .connect(ServerName::try_from("127.0.0.1").unwrap(), tunnel_h2)
            .await
            .unwrap();
        assert_eq!(
            tls_h2.get_ref().1.alpn_protocol(),
            Some(b"h2".as_slice()),
            "прокси обязан согласовать ALPN h2"
        );

        let (mut sender_h2, conn_h2) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls_h2))
                .await
                .unwrap();
        let h2_driver = tokio::spawn(async move {
            let _ = conn_h2.await;
        });

        let h2_req = Request::builder()
            .uri(format!("https://{origin_addr}/api/feed"))
            .body(empty_body())
            .unwrap();
        let h2_resp = sender_h2.send_request(h2_req).await.unwrap();
        assert_eq!(h2_resp.status(), StatusCode::OK);
        let h2_bytes = h2_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(h2_bytes, Bytes::from_static(expected_json.as_bytes()));

        drop(sender_h2);
        let _ = h2_driver.await;

        let snap = proxy.stats();
        assert_eq!(snap.connect_mitm, 2);
        assert_eq!(snap.connect_passthrough, 0);
        assert_eq!(snap.requests_blocked, 1);
        assert_eq!(snap.requests_rewritten, 1);
        assert_eq!(snap.responses_transformed, 2);

        proxy.shutdown().await;
        origin_task.abort();
    }

    #[tokio::test]
    async fn connect_passthrough_preserves_original_server_certificate() {
        let (origin_addr, origin_ca, origin_task) = spawn_test_https_origin().await;

        // Дефолтный PassthroughPolicy переводит 127.0.0.1 в слепой туннель без MITM
        let proxy = ProxyServer::start(ProxyConfig::default(), Arc::new(TestShieldInterceptor))
            .await
            .unwrap();

        let tunnel = open_connect_tunnel(proxy.local_addr(), &origin_addr.to_string()).await;
        // Доверяем ТОЛЬКО сертификату origin (НЕ эфемерному CA прокси!)
        let tls = make_tls_client(origin_ca.ca_cert_der(), &[b"http/1.1"])
            .connect(ServerName::try_from("127.0.0.1").unwrap(), tunnel)
            .await
            .expect("при passthrough клиент обязан увидеть оригинальный сертификат origin");

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .unwrap();
        let driver = tokio::spawn(async move {
            let _ = conn.await;
        });

        // Даже `/blocked.js` при passthrough доходит до origin без вмешательства
        let req = Request::builder()
            .uri("/blocked.js")
            .header(HOST, origin_addr.to_string())
            .body(empty_body())
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes, Bytes::from_static(b"origin-ok"));

        drop(sender);
        let _ = driver.await;

        let snap = proxy.stats();
        assert_eq!(snap.connect_passthrough, 1);
        assert_eq!(snap.connect_mitm, 0);

        proxy.shutdown().await;
        origin_task.abort();
    }

    #[tokio::test]
    async fn websocket_upgrade_proxies_allowed_and_blocks_denied_endpoints() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let ws_origin = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = ws_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let svc = service_fn(|mut req: Request<Incoming>| async move {
                        let on_up = hyper::upgrade::on(&mut req);
                        tokio::spawn(async move {
                            if let Ok(upgraded) = on_up.await {
                                let mut io = TokioIo::new(upgraded);
                                let mut buf = [0u8; 64];
                                if let Ok(n) = io.read(&mut buf).await {
                                    let _ = io.write_all(&buf[..n]).await;
                                }
                            }
                        });
                        let resp: Response<ProxyBody> = Response::builder()
                            .status(StatusCode::SWITCHING_PROTOCOLS)
                            .header(CONNECTION, "Upgrade")
                            .header(UPGRADE, "websocket")
                            .header("sec-websocket-accept", "dummy-accept")
                            .body(empty_body())
                            .unwrap();
                        Ok::<_, Infallible>(resp)
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });

        let cfg = ProxyConfig::default().with_passthrough(Arc::new(PassthroughPolicy::empty()));
        let proxy = ProxyServer::start(cfg, Arc::new(TestShieldInterceptor))
            .await
            .unwrap();

        // 1. Заблокированный WebSocket (`/ws/ads`)
        let tcp_blk = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let (mut sender_blk, conn_blk) =
            hyper::client::conn::http1::handshake(TokioIo::new(tcp_blk))
                .await
                .unwrap();
        let d_blk = tokio::spawn(async move {
            let _ = conn_blk.with_upgrades().await;
        });
        let req_blk = Request::builder()
            .uri(format!("http://{ws_addr}/ws/ads"))
            .header(HOST, ws_addr.to_string())
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13")
            .body(empty_body())
            .unwrap();
        let resp_blk = sender_blk.send_request(req_blk).await.unwrap();
        assert_eq!(resp_blk.status(), StatusCode::FORBIDDEN);
        drop(sender_blk);
        let _ = d_blk.await;

        // 2. Разрешённый WebSocket (`/ws/chat`) + проверка двунаправленного эхо
        let tcp_ok = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let (mut sender_ok, conn_ok) = hyper::client::conn::http1::handshake(TokioIo::new(tcp_ok))
            .await
            .unwrap();
        let d_ok = tokio::spawn(async move {
            let _ = conn_ok.with_upgrades().await;
        });
        let req_ok = Request::builder()
            .uri(format!("http://{ws_addr}/ws/chat"))
            .header(HOST, ws_addr.to_string())
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13")
            .body(empty_body())
            .unwrap();
        let mut resp_ok = sender_ok.send_request(req_ok).await.unwrap();
        assert_eq!(resp_ok.status(), StatusCode::SWITCHING_PROTOCOLS);

        let upgraded = hyper::upgrade::on(&mut resp_ok).await.unwrap();
        let mut ws_io = TokioIo::new(upgraded);
        ws_io.write_all(b"hello-ws-proxy").await.unwrap();
        let mut echo = [0u8; 14];
        ws_io.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"hello-ws-proxy");

        drop(ws_io);
        drop(sender_ok);
        let _ = d_ok.await;

        let snap = proxy.stats();
        assert_eq!(snap.websockets_blocked, 1);
        assert_eq!(snap.websockets_proxied, 1);

        proxy.shutdown().await;
        ws_origin.abort();
    }
}
