use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PublicKeyData, SerialNumber, PKCS_ECDSA_P256_SHA256,
};
use rustls::crypto::CryptoProvider;
use rustls::ServerConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

const DEFAULT_CACHE_CAPACITY: usize = 1024;
const CA_VALIDITY_DAYS: i64 = 365;
const LEAF_VALIDITY_DAYS: i64 = 30;

struct CachedServerConfig {
    config: Arc<ServerConfig>,
    last_used: AtomicU64,
}

/// Эфемерный корневой CA (ECDSA P-256) в оперативной памяти + генератор leaf-сертификатов
/// с потокобезопасным кэшем `rustls::ServerConfig`.
///
/// Никакие ключи и сертификаты не пишутся на диск и не устанавливаются в системное хранилище:
/// Chromium/WebView2 доверяет цепочке через `--ignore-certificate-errors-spki-list`.
pub struct EphemeralCa {
    issuer: Issuer<'static, KeyPair>,
    ca_cert_der: CertificateDer<'static>,
    ca_spki_pin: String,
    leaf_key: KeyPair,
    leaf_key_pkcs8_der: Vec<u8>,
    leaf_spki_pin: String,
    crypto_provider: Arc<CryptoProvider>,
    next_serial: AtomicU64,
    tick: AtomicU64,
    cache_capacity: usize,
    cache: RwLock<HashMap<String, CachedServerConfig>>,
}

impl EphemeralCa {
    /// Генерирует новый эфемерный CA и сессионный ключ для leaf-сертификатов.
    pub fn generate() -> Result<Self> {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }

    pub fn with_capacity(cache_capacity: usize) -> Result<Self> {
        let now = OffsetDateTime::now_utc();

        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .context("не удалось сгенерировать ключ эфемерного CA (P-256)")?;
        let ca_spki_pin = compute_spki_sha256_base64(&ca_key.subject_public_key_info());

        let mut ca_params = CertificateParams::default();
        let mut ca_dn = DistinguishedName::new();
        ca_dn.push(DnType::CommonName, "OPVS Shield Ephemeral CA");
        ca_dn.push(DnType::OrganizationName, "OPVS Shield Local Proxy");
        ca_params.distinguished_name = ca_dn;
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        ca_params.serial_number = Some(SerialNumber::from(1u64));
        ca_params.not_before = now - Duration::days(1);
        ca_params.not_after = now + Duration::days(CA_VALIDITY_DAYS);

        let ca_cert = ca_params
            .self_signed(&ca_key)
            .context("не удалось самоподписать эфемерный CA")?;
        let ca_cert_der = CertificateDer::from(ca_cert.der().to_vec());
        let issuer = Issuer::new(ca_params, ca_key);

        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .context("не удалось сгенерировать сессионный leaf-ключ (P-256)")?;
        let leaf_spki_pin = compute_spki_sha256_base64(&leaf_key.subject_public_key_info());
        let leaf_key_pkcs8_der = leaf_key.serialize_der();

        let crypto_provider = crate::ring_crypto_provider();

        Ok(Self {
            issuer,
            ca_cert_der,
            ca_spki_pin,
            leaf_key,
            leaf_key_pkcs8_der,
            leaf_spki_pin,
            crypto_provider,
            next_serial: AtomicU64::new(2),
            tick: AtomicU64::new(1),
            cache_capacity: cache_capacity.max(16),
            cache: RwLock::new(HashMap::with_capacity(64)),
        })
    }

    /// Base64(SHA-256(DER(SubjectPublicKeyInfo))) корневого эфемерного CA.
    pub fn ca_spki_pin(&self) -> &str {
        &self.ca_spki_pin
    }

    /// Base64(SHA-256(DER(SubjectPublicKeyInfo))) сессионного leaf-ключа.
    pub fn leaf_spki_pin(&self) -> &str {
        &self.leaf_spki_pin
    }

    /// Готовое значение для флага Chromium/WebView2 `--ignore-certificate-errors-spki-list=<...>`.
    /// Передаём оба пина (CA и leaf), чтобы Chromium принимал цепочку независимо от версии проверки.
    pub fn spki_list_arg_value(&self) -> String {
        format!("{},{}", self.ca_spki_pin, self.leaf_spki_pin)
    }

    /// DER-сертификат корневого эфемерного CA (полезно для тестов и опциональной диагностики).
    pub fn ca_cert_der(&self) -> &CertificateDer<'static> {
        &self.ca_cert_der
    }

    /// Возвращает закэшированный или свежеподписанный `rustls::ServerConfig` для целевого хоста
    /// (домен или IP-адрес). Поддерживает ALPN `h2` и `http/1.1`.
    pub fn server_config_for_host(&self, raw_host: &str) -> Result<Arc<ServerConfig>> {
        let host = normalize_host(raw_host)
            .with_context(|| format!("некорректный хост для выпуска сертификата: {raw_host:?}"))?;

        if let Ok(guard) = self.cache.read() {
            if let Some(entry) = guard.get(&host) {
                let t = self.tick.fetch_add(1, Ordering::Relaxed);
                entry.last_used.store(t, Ordering::Relaxed);
                return Ok(Arc::clone(&entry.config));
            }
        }

        let built = Arc::new(self.build_server_config(&host)?);

        if let Ok(mut guard) = self.cache.write() {
            if let Some(existing) = guard.get(&host) {
                let t = self.tick.fetch_add(1, Ordering::Relaxed);
                existing.last_used.store(t, Ordering::Relaxed);
                return Ok(Arc::clone(&existing.config));
            }

            if guard.len() >= self.cache_capacity {
                evict_oldest_quarter(&mut guard);
            }

            let t = self.tick.fetch_add(1, Ordering::Relaxed);
            guard.insert(
                host,
                CachedServerConfig {
                    config: Arc::clone(&built),
                    last_used: AtomicU64::new(t),
                },
            );
        }

        Ok(built)
    }

    pub fn cached_hosts_count(&self) -> usize {
        self.cache.read().map(|g| g.len()).unwrap_or(0)
    }

    fn build_server_config(&self, host: &str) -> Result<ServerConfig> {
        let now = OffsetDateTime::now_utc();
        let serial = self.next_serial.fetch_add(1, Ordering::Relaxed);

        let mut leaf_params = CertificateParams::new(vec![host.to_string()])
            .with_context(|| format!("не удалось сформировать SAN для хоста {host}"))?;

        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, host);
        dn.push(DnType::OrganizationName, "OPVS Shield");
        leaf_params.distinguished_name = dn;
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.use_authority_key_identifier_extension = true;
        leaf_params.serial_number = Some(SerialNumber::from(serial));
        leaf_params.not_before = now - Duration::days(1);
        leaf_params.not_after = now + Duration::days(LEAF_VALIDITY_DAYS);

        let leaf_cert = leaf_params
            .signed_by(&self.leaf_key, &self.issuer)
            .with_context(|| format!("не удалось подписать leaf-сертификат для {host}"))?;
        let leaf_cert_der = CertificateDer::from(leaf_cert.der().to_vec());

        let key_der =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key_pkcs8_der.clone()));

        let mut server_cfg = ServerConfig::builder_with_provider(Arc::clone(&self.crypto_provider))
            .with_safe_default_protocol_versions()
            .context("ошибка выбора версий TLS для ServerConfig")?
            .with_no_client_auth()
            .with_single_cert(vec![leaf_cert_der, self.ca_cert_der.clone()], key_der)
            .with_context(|| format!("не удалось собрать ServerConfig для {host}"))?;

        server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(server_cfg)
    }
}

fn compute_spki_sha256_base64(spki_der: &[u8]) -> String {
    let digest = Sha256::digest(spki_der);
    B64.encode(digest)
}

fn evict_oldest_quarter(map: &mut HashMap<String, CachedServerConfig>) {
    let target_remove = (map.len() / 4).max(1);
    let mut ages: Vec<(String, u64)> = map
        .iter()
        .map(|(k, v)| (k.clone(), v.last_used.load(Ordering::Relaxed)))
        .collect();
    ages.sort_unstable_by_key(|(_, ts)| *ts);
    for (key, _) in ages.into_iter().take(target_remove) {
        map.remove(&key);
    }
}

/// Нормализует authority/SNI в чистый хост (без порта, квадратных скобок IPv6 и завершающей точки).
pub fn normalize_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // IPv6 в скобках: `[::1]:443` или `[::1]`
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let ip_str = &rest[..end];
        let ip: IpAddr = ip_str.parse().ok()?;
        return Some(ip.to_string());
    }

    // Голый IPv6 без скобок (содержит >= 2 двоеточий)
    if trimmed.matches(':').count() >= 2 {
        let ip: IpAddr = trimmed.parse().ok()?;
        return Some(ip.to_string());
    }

    // host:port или просто host / IPv4
    let host_part = trimmed
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(trimmed)
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if host_part.is_empty() || host_part.len() > 253 {
        return None;
    }

    if let Ok(ip) = host_part.parse::<IpAddr>() {
        return Some(ip.to_string());
    }

    // Проверка символов DNS-имени
    if host_part.bytes().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'_'
    }) {
        Some(host_part)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::ClientConfig;
    use rustls::RootCertStore;
    use rustls_pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn spki_pins_are_valid_sha256_base64_and_distinct() {
        let ca = EphemeralCa::generate().expect("CA должен создаться");
        let ca_pin = ca.ca_spki_pin();
        let leaf_pin = ca.leaf_spki_pin();

        assert_eq!(B64.decode(ca_pin).unwrap().len(), 32);
        assert_eq!(B64.decode(leaf_pin).unwrap().len(), 32);
        assert_ne!(ca_pin, leaf_pin);
        assert_eq!(ca.spki_list_arg_value(), format!("{ca_pin},{leaf_pin}"));
    }

    #[test]
    fn normalize_host_handles_domains_ports_and_ips() {
        assert_eq!(
            normalize_host("Example.COM:443").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            normalize_host("cdn.site.org.").as_deref(),
            Some("cdn.site.org")
        );
        assert_eq!(
            normalize_host("127.0.0.1:8443").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(normalize_host("[::1]:443").as_deref(), Some("::1"));
        assert_eq!(normalize_host("::1").as_deref(), Some("::1"));
        assert!(normalize_host("").is_none());
        assert!(normalize_host("bad host/path").is_none());
    }

    #[test]
    fn server_config_cache_hits_and_evicts_cleanly() {
        let ca = EphemeralCa::with_capacity(16).expect("CA должен создаться");
        let a1 = ca.server_config_for_host("example.com").unwrap();
        let a2 = ca.server_config_for_host("EXAMPLE.COM:443").unwrap();
        assert!(
            Arc::ptr_eq(&a1, &a2),
            "повторный запрос должен попадать в кэш"
        );

        for i in 0..24 {
            let h = format!("host-{i}.example.test");
            let _ = ca.server_config_for_host(&h).unwrap();
        }
        assert!(ca.cached_hosts_count() <= 16);
    }

    #[tokio::test]
    async fn leaf_cert_passes_real_rustls_handshake_against_ephemeral_ca() {
        let ca = EphemeralCa::generate().expect("CA должен создаться");
        let server_cfg = ca.server_config_for_host("media.opvs.test").unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(ca.ca_cert_der().clone()).unwrap();
        let client_cfg = ClientConfig::builder_with_provider(crate::ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let (client_io, server_io) = tokio::io::duplex(4096);
        let acceptor = tokio_rustls::TlsAcceptor::from(server_cfg);
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

        let server_task = tokio::spawn(async move {
            let mut tls = acceptor.accept(server_io).await.expect("server handshake");
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            tls.write_all(b"pong").await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let server_name = ServerName::try_from("media.opvs.test").unwrap();
        let mut client_tls = connector
            .connect(server_name, client_io)
            .await
            .expect("client handshake должен верифицировать leaf через эфемерный CA");
        client_tls.write_all(b"ping").await.unwrap();
        let mut resp = [0u8; 4];
        client_tls.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"pong");

        server_task.await.unwrap();
    }
}
