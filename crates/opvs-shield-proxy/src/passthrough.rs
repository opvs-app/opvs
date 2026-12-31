use std::sync::RwLock;

use crate::ca::normalize_host;

/// Причина, по которой TLS-соединение переводится в слепой туннель (`copy_bidirectional`)
/// без MITM-расшифровки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughReason {
    /// Локальный адрес (`localhost`, `127.0.0.1`, `::1`, `*.local`).
    LocalHost,
    /// Google Auth / BotGuard / Widevine DRM / Microsoft Edge CDM / системные сервисы с пиннингом.
    AuthOrDrm,
    /// Тяжёлые медиа-CDN (видеочанки YouTube/Netflix/Twitch, DRM-аудио) — ноль CPU/RAM на стримы.
    MediaStream,
    /// Пользовательское правило или белый список хостов.
    UserRule,
}

/// Точные хосты авторизации, BotGuard и DRM-лицензирования.
const AUTH_DRM_EXACT: &[&str] = &[
    "accounts.google.com",
    "accounts.youtube.com",
    "apis.google.com",
    "oauth2.googleapis.com",
    "jnn-pa.googleapis.com",
    "widevine.googleapis.com",
    "update.googleapis.com",
    "clients2.google.com",
    "safebrowsing.googleapis.com",
    "licensing.mp.microsoft.com",
    "edge.microsoft.com",
    "login.live.com",
    "login.microsoftonline.com",
];

/// Доменные суффиксы (матчат сам домен и любые поддомены) для DRM и системных сервисов.
const AUTH_DRM_SUFFIXES: &[&str] = &[
    "widevine.com",
    "gvt1.com",
    "gvt2.com",
    "msedge.net",
    "recaptcha.net",
];

/// Доменные суффиксы тяжёлых медиапотоков.
/// Важно: API и плейлисты (`youtube.com`, `spclient.wg.spotify.com`, `usher.ttvnw.net`,
/// `adstudio-assets.scdn.co`) сюда намеренно НЕ включены и остаются под MITM.
const MEDIA_STREAM_SUFFIXES: &[&str] = &["googlevideo.com", "nflxvideo.net", "nflxso.net"];

/// Пары `(prefix, suffix)` для точечного обхода медиасегментов без захвата рекламных поддоменов.
const MEDIA_STREAM_PREFIX_SUFFIX: &[(&str, &str)] = &[
    ("video-edge-", "ttvnw.net"),
    ("audio4-", "scdn.co"),
    ("audio-ak-", "spotifycdn.com"),
    ("audio-gm-", "spotifycdn.com"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostRule {
    Exact(String),
    Suffix(String),
}

impl HostRule {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            return None;
        }
        if let Some(exact_raw) = trimmed.strip_prefix('=') {
            return normalize_host(exact_raw).map(Self::Exact);
        }
        let cleaned = trimmed
            .strip_prefix("*.")
            .or_else(|| trimmed.strip_prefix('.'))
            .unwrap_or(trimmed);
        normalize_host(cleaned).map(Self::Suffix)
    }

    fn matches(&self, host: &str) -> bool {
        match self {
            Self::Exact(target) => host == target,
            Self::Suffix(suffix) => domain_matches(host, suffix),
        }
    }
}

/// Политика SNI-passthrough: решает на этапе `CONNECT`, расшифровывать ли туннель
/// или пробрасывать TCP-поток насквозь без вмешательства в TLS.
pub struct PassthroughPolicy {
    enable_default_localhost: bool,
    enable_default_auth_drm: bool,
    enable_default_media_streams: bool,
    user_rules: RwLock<Vec<HostRule>>,
}

impl Default for PassthroughPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl PassthroughPolicy {
    pub fn new() -> Self {
        Self {
            enable_default_localhost: true,
            enable_default_auth_drm: true,
            enable_default_media_streams: true,
            user_rules: RwLock::new(Vec::new()),
        }
    }

    /// Создаёт политику с отключёнными встроенными правилами (удобно для тестов MITM).
    pub fn empty() -> Self {
        Self {
            enable_default_localhost: false,
            enable_default_auth_drm: false,
            enable_default_media_streams: false,
            user_rules: RwLock::new(Vec::new()),
        }
    }

    /// Заменяет пользовательский список хостов/суффиксов passthrough.
    /// Поддерживаются форматы `example.com`, `*.example.com`, `=exact.example.com`.
    pub fn set_user_rules<I, S>(&self, rules: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let parsed: Vec<HostRule> = rules
            .into_iter()
            .filter_map(|r| HostRule::parse(r.as_ref()))
            .collect();
        let mut guard = self.user_rules.write().unwrap_or_else(|e| e.into_inner());
        *guard = parsed;
    }

    /// Добавляет одно пользовательское правило passthrough.
    pub fn add_user_rule(&self, raw: &str) -> bool {
        let Some(rule) = HostRule::parse(raw) else {
            return false;
        };
        let mut guard = self.user_rules.write().unwrap_or_else(|e| e.into_inner());
        if !guard.contains(&rule) {
            guard.push(rule);
        }
        true
    }

    /// Определяет, должен ли туннель до `raw_host` идти в слепой passthrough.
    pub fn decide(&self, raw_host: &str) -> Option<PassthroughReason> {
        let host = normalize_host(raw_host)?;

        if self.enable_default_localhost && is_local_host(&host) {
            return Some(PassthroughReason::LocalHost);
        }

        if self.enable_default_auth_drm && is_auth_or_drm_host(&host) {
            return Some(PassthroughReason::AuthOrDrm);
        }

        if self.enable_default_media_streams && is_media_stream_host(&host) {
            return Some(PassthroughReason::MediaStream);
        }

        let guard = self.user_rules.read().unwrap_or_else(|e| e.into_inner());
        if guard.iter().any(|r| r.matches(&host)) {
            return Some(PassthroughReason::UserRule);
        }

        None
    }
}

fn is_local_host(host: &str) -> bool {
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || domain_matches(host, "local")
        || domain_matches(host, "localhost")
}

fn is_auth_or_drm_host(host: &str) -> bool {
    AUTH_DRM_EXACT.contains(&host) || AUTH_DRM_SUFFIXES.iter().any(|s| domain_matches(host, s))
}

fn is_media_stream_host(host: &str) -> bool {
    if MEDIA_STREAM_SUFFIXES
        .iter()
        .any(|s| domain_matches(host, s))
    {
        return true;
    }
    MEDIA_STREAM_PREFIX_SUFFIX
        .iter()
        .any(|(prefix, suffix)| host.starts_with(prefix) && domain_matches(host, suffix))
}

/// Проверяет совпадение домена по границе точки: `domain_matches("a.b.com", "b.com") == true`,
/// но `domain_matches("evilb.com", "b.com") == false`.
pub fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_bypasses_auth_drm_and_heavy_media_streams() {
        let policy = PassthroughPolicy::new();

        assert_eq!(
            policy.decide("accounts.google.com:443"),
            Some(PassthroughReason::AuthOrDrm)
        );
        assert_eq!(
            policy.decide("jnn-pa.googleapis.com"),
            Some(PassthroughReason::AuthOrDrm)
        );
        assert_eq!(
            policy.decide("licensing.mp.microsoft.com"),
            Some(PassthroughReason::AuthOrDrm)
        );
        assert_eq!(
            policy.decide("cdn.widevine.com"),
            Some(PassthroughReason::AuthOrDrm)
        );
        assert_eq!(
            policy.decide("edgedl.me.gvt1.com"),
            Some(PassthroughReason::AuthOrDrm)
        );
        assert_eq!(
            policy.decide("rr5---sn-4g5ednsz.googlevideo.com"),
            Some(PassthroughReason::MediaStream)
        );
        assert_eq!(
            policy.decide("ipv4-c001-fra001-ix.1.oca.nflxvideo.net"),
            Some(PassthroughReason::MediaStream)
        );
        assert_eq!(
            policy.decide("video-edge-2ca3bc.fra02.abs.hls.ttvnw.net"),
            Some(PassthroughReason::MediaStream)
        );
        assert_eq!(
            policy.decide("audio4-fa.scdn.co"),
            Some(PassthroughReason::MediaStream)
        );
        assert_eq!(
            policy.decide("127.0.0.1:8080"),
            Some(PassthroughReason::LocalHost)
        );
        assert_eq!(
            policy.decide("[::1]:443"),
            Some(PassthroughReason::LocalHost)
        );
    }

    #[test]
    fn default_policy_keeps_api_playlists_and_ad_hosts_under_mitm() {
        let policy = PassthroughPolicy::new();

        for host in [
            "www.youtube.com",
            "open.spotify.com",
            "spclient.wg.spotify.com",
            "gew4-spclient.spotify.com",
            "adstudio-assets.scdn.co",
            "adstudio.spotify.com",
            "usher.ttvnw.net",
            "gql.twitch.tv",
            "v2.plrjs.org",
            "animejoya.ru",
            "incvideo1.online",
            "evilgooglevideo.com",
        ] {
            assert_eq!(
                policy.decide(host),
                None,
                "хост {host} обязан оставаться под MITM"
            );
        }
    }

    #[test]
    fn user_rules_support_suffix_wildcard_and_exact_match() {
        let policy = PassthroughPolicy::new();
        policy.set_user_rules(["*.bank.example", "=only.this.test", "pinned.org"]);

        assert_eq!(
            policy.decide("api.bank.example"),
            Some(PassthroughReason::UserRule)
        );
        assert_eq!(
            policy.decide("bank.example"),
            Some(PassthroughReason::UserRule)
        );
        assert_eq!(
            policy.decide("only.this.test"),
            Some(PassthroughReason::UserRule)
        );
        assert_eq!(policy.decide("sub.only.this.test"), None);
        assert_eq!(
            policy.decide("sub.pinned.org"),
            Some(PassthroughReason::UserRule)
        );
    }
}
