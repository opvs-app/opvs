use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use http::{Request, Response};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::debug;

use crate::body::ProxyBody;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 16;

/// Пул исходящих HTTP/1.1 + HTTP/2 соединений к upstream-серверам и TLS/TCP-коннектор
/// для проброса WebSocket и SNI-passthrough.
#[derive(Clone)]
pub struct UpstreamClient {
    http: Client<HttpsConnector<HttpConnector>, ProxyBody>,
    ws_tls: TlsConnector,
    connect_timeout: Duration,
}

impl UpstreamClient {
    /// Создаёт клиент с объединением встроенных корней Mozilla (`webpki-roots`),
    /// системного хранилища ОС (`rustls-native-certs`) и опциональных дополнительных корней.
    pub fn new(extra_roots: &[CertificateDer<'static>]) -> Result<Self> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let native = rustls_native_certs::load_native_certs();
        if !native.errors.is_empty() {
            debug!(
                errors = native.errors.len(),
                loaded = native.certs.len(),
                "opvs-shield-proxy: частичные ошибки чтения системного хранилища корней ОС"
            );
        }
        for cert in native.certs {
            let _ = roots.add(cert);
        }

        for cert in extra_roots {
            roots
                .add(cert.clone())
                .context("некорректный дополнительный корневой сертификат upstream")?;
        }

        let provider = crate::ring_crypto_provider();

        let tls_http = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .context("ошибка выбора версий TLS для upstream HTTP")?
            .with_root_certificates(roots.clone())
            .with_no_client_auth();

        // Для `wss://` обязательно фиксируем ALPN строго в `http/1.1`,
        // чтобы upstream принял `Upgrade: websocket` (101 Switching Protocols).
        let mut tls_ws = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("ошибка выбора версий TLS для upstream WebSocket")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls_ws.alpn_protocols = vec![b"http/1.1".to_vec()];

        let mut http_connector = HttpConnector::new();
        http_connector.enforce_http(false);
        http_connector.set_nodelay(true);
        http_connector.set_connect_timeout(Some(DEFAULT_CONNECT_TIMEOUT));

        let https_connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls_http)
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http_connector);

        let http = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(DEFAULT_POOL_IDLE_TIMEOUT)
            .pool_max_idle_per_host(DEFAULT_POOL_MAX_IDLE_PER_HOST)
            .build(https_connector);

        Ok(Self {
            http,
            ws_tls: TlsConnector::from(Arc::new(tls_ws)),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        })
    }

    /// Отправляет HTTP/1.1 или HTTP/2 запрос к upstream и возвращает потоковый ответ.
    pub async fn send_http(
        &self,
        req: Request<ProxyBody>,
    ) -> Result<Response<Incoming>, hyper_util::client::legacy::Error> {
        self.http.request(req).await
    }

    /// Устанавливает прямое TCP-соединение до `host:port` с таймаутом и `TCP_NODELAY`.
    pub async fn connect_tcp(&self, host: &str, port: u16) -> Result<TcpStream> {
        let addr = format_host_port(host, port);
        let stream = tokio::time::timeout(self.connect_timeout, TcpStream::connect(&addr))
            .await
            .with_context(|| format!("таймаут TCP-подключения к {addr}"))?
            .with_context(|| format!("ошибка TCP-подключения к {addr}"))?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    /// Устанавливает TLS-соединение (ALPN `http/1.1`) до `host:port` для WebSocket Upgrade.
    pub async fn connect_tls_http1(&self, host: &str, port: u16) -> Result<TlsStream<TcpStream>> {
        let tcp = self.connect_tcp(host, port).await?;
        let clean_host = host.trim_start_matches('[').trim_end_matches(']');
        let server_name = ServerName::try_from(clean_host.to_string())
            .with_context(|| format!("некорректный SNI upstream: {host:?}"))?;
        tokio::time::timeout(self.connect_timeout, self.ws_tls.connect(server_name, tcp))
            .await
            .with_context(|| format!("таймаут TLS-рукопожатия к {host}:{port}"))?
            .with_context(|| format!("ошибка TLS-рукопожатия к {host}:{port}"))
    }
}

/// Форматирует `host:port` с корректными квадратными скобками для IPv6.
pub fn format_host_port(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ca::EphemeralCa;

    #[test]
    fn format_host_port_wraps_ipv6_and_preserves_domains() {
        assert_eq!(format_host_port("example.com", 443), "example.com:443");
        assert_eq!(format_host_port("127.0.0.1", 8080), "127.0.0.1:8080");
        assert_eq!(format_host_port("::1", 443), "[::1]:443");
        assert_eq!(format_host_port("[::1]", 443), "[::1]:443");
    }

    #[test]
    fn upstream_client_builds_with_default_and_extra_roots() {
        let ca = EphemeralCa::generate().expect("CA должен создаться");
        let _default = UpstreamClient::new(&[]).expect("базовый UpstreamClient должен собраться");
        let _with_extra = UpstreamClient::new(std::slice::from_ref(ca.ca_cert_der()))
            .expect("UpstreamClient с доп. корнем должен собраться");
    }
}
