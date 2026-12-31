use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use opvs_core::{IceServerConfig, TurnMode, TurnSettings};
use serde_json::{json, Value};

const CLEAN_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const MAX_ICE_SERVERS: usize = 24;

pub fn default_stun_servers() -> Vec<IceServerConfig> {
    vec![
        IceServerConfig {
            urls: vec!["stun:stun.l.google.com:19302".to_string()],
            username: None,
            credential: None,
        },
        IceServerConfig {
            urls: vec!["stun:stun.cloudflare.com:3478".to_string()],
            username: None,
            credential: None,
        },
    ]
}

pub fn default_ice_servers() -> Vec<IceServerConfig> {
    let mut list = default_stun_servers();
    for url in [
        "turn:openrelay.metered.ca:80",
        "turn:openrelay.metered.ca:443",
    ] {
        list.push(IceServerConfig {
            urls: vec![url.to_string()],
            username: Some("openrelayproject".to_string()),
            credential: Some("openrelayproject".to_string()),
        });
    }
    list
}

pub fn is_valid_ice_url(raw: &str) -> bool {
    let u = raw.trim();
    if u.is_empty() || u.len() > 512 || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let lower = u.to_ascii_lowercase();
    lower.starts_with("stun:") || lower.starts_with("turn:") || lower.starts_with("turns:")
}

pub fn has_stun_server(servers: &[IceServerConfig]) -> bool {
    servers.iter().any(|s| {
        s.urls
            .iter()
            .any(|u| u.trim().to_ascii_lowercase().starts_with("stun:"))
    })
}

/// Отфильтровывает неподдерживаемые `webrtc-ice 0.12` URL (`turns:` и `?transport=tcp`)
/// перед передачей в `RTCIceServer`.
pub fn filter_webrtc_ice_servers(servers: &[IceServerConfig]) -> Vec<IceServerConfig> {
    servers
        .iter()
        .filter_map(|s| {
            let urls: Vec<String> = s
                .urls
                .iter()
                .map(|u| u.trim())
                .filter(|u| {
                    let low = u.to_ascii_lowercase();
                    !low.is_empty() && !low.starts_with("turns:") && !low.contains("transport=tcp")
                })
                .map(str::to_string)
                .collect();
            if urls.is_empty() {
                None
            } else {
                Some(IceServerConfig {
                    urls,
                    username: s.username.clone(),
                    credential: s.credential.clone(),
                })
            }
        })
        .collect()
}

/// Валидирует и очищает список `IceServerConfig` (используется для входящего `TurnConfig` от хоста).
pub fn validate_ice_servers(servers: &[IceServerConfig]) -> Result<Vec<IceServerConfig>> {
    if servers.is_empty() {
        bail!("iceServers list is empty");
    }
    if servers.len() > MAX_ICE_SERVERS {
        bail!("Too many entries in iceServers (max {MAX_ICE_SERVERS})");
    }

    let mut clean = Vec::with_capacity(servers.len());
    for srv in servers {
        if srv.urls.is_empty() {
            bail!("One of the iceServers entries has an empty urls field");
        }
        let mut clean_urls = Vec::with_capacity(srv.urls.len());
        for raw_url in &srv.urls {
            if !is_valid_ice_url(raw_url) {
                bail!("Invalid ICE URL: {raw_url}");
            }
            clean_urls.push(raw_url.trim().to_string());
        }
        let username = srv
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(256).collect());
        let credential = srv
            .credential
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(512).collect());
        clean.push(IceServerConfig {
            urls: clean_urls,
            username,
            credential,
        });
    }
    Ok(clean)
}

/// Парсит и валидирует JSON-массив (или одиночный объект) `iceServers` формата WebRTC.
pub fn validate_ice_servers_json(raw: &Value) -> Result<Vec<IceServerConfig>> {
    let items: Vec<&Value> = match raw {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![raw],
        _ => bail!("iceServers must be a JSON array of objects"),
    };

    if items.is_empty() {
        bail!("iceServers list is empty");
    }
    if items.len() > MAX_ICE_SERVERS {
        bail!("Too many entries in iceServers (max {MAX_ICE_SERVERS})");
    }

    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            bail!("Each iceServers entry must be a JSON object");
        };
        let Some(urls_val) = obj.get("urls") else {
            bail!("An iceServers entry is missing the urls field");
        };

        let urls = match urls_val {
            Value::String(s) => {
                if !is_valid_ice_url(s) {
                    bail!("Invalid ICE URL: {s}");
                }
                vec![s.trim().to_string()]
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    bail!("urls array must not be empty");
                }
                let mut list = Vec::with_capacity(arr.len());
                for u in arr {
                    let Some(s) = u.as_str() else {
                        bail!("urls entries must be strings");
                    };
                    if !is_valid_ice_url(s) {
                        bail!("Invalid ICE URL: {s}");
                    }
                    list.push(s.trim().to_string());
                }
                list
            }
            _ => bail!("urls must be a string or an array of strings"),
        };

        let username = obj
            .get("username")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(256).collect());
        let credential = obj
            .get("credential")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(512).collect());

        parsed.push(IceServerConfig {
            urls,
            username,
            credential,
        });
    }

    validate_ice_servers(&parsed)
}

pub async fn fetch_cloudflare_turn_credentials(
    token_id: &str,
    api_token: &str,
    timeout_secs: u64,
) -> Result<Vec<IceServerConfig>> {
    let tid = token_id.trim();
    let tok = api_token.trim();

    if tid.len() < 4
        || tid.len() > 128
        || !tid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("Invalid Cloudflare TURN Token ID");
    }
    if tok.is_empty() || tok.contains('\n') || tok.contains('\r') || tok.len() > 512 {
        bail!("Invalid Cloudflare API Token");
    }

    let url = format!("https://rtc.live.cloudflare.com/v1/turn/keys/{tid}/credentials/generate");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs.max(3)))
        .user_agent(CLEAN_USER_AGENT)
        .build()
        .map_err(|e| anyhow!("HTTP client init failed: {e}"))?;

    let resp = client
        .post(&url)
        .bearer_auth(tok)
        .json(&json!({ "ttl": 86400 }))
        .send()
        .await
        .map_err(|e| anyhow!("Cloudflare TURN connection failed: {e}"))?;

    let status = resp.status();
    let body_text = resp
        .text()
        .await
        .map_err(|e| anyhow!("Failed to read Cloudflare TURN response: {e}"))?;

    if !status.is_success() {
        let detail: String = body_text.trim().chars().take(140).collect();
        if detail.is_empty() {
            bail!("Cloudflare API HTTP {}", status.as_u16());
        }
        bail!("Cloudflare API HTTP {}: {detail}", status.as_u16());
    }

    let parsed: Value = serde_json::from_str(&body_text)
        .map_err(|e| anyhow!("Invalid JSON from Cloudflare TURN: {e}"))?;
    let Some(ice_raw) = parsed.get("iceServers") else {
        bail!("Cloudflare response is missing iceServers");
    };

    let mut servers = validate_ice_servers_json(ice_raw)?;
    if !has_stun_server(&servers) {
        let mut with_stun = default_stun_servers();
        with_stun.append(&mut servers);
        with_stun.truncate(MAX_ICE_SERVERS);
        servers = with_stun;
    }
    Ok(servers)
}

fn resolve_local_modes(settings: &TurnSettings) -> Result<(Vec<IceServerConfig>, String)> {
    match settings.mode {
        TurnMode::Default => Ok((
            default_ice_servers(),
            "Using built-in TURN/STUN pool".to_string(),
        )),
        TurnMode::ExpressTurn => {
            let user = settings.expressturn_user.trim();
            let pwd = settings.expressturn_pass.trim();
            if user.is_empty() || pwd.is_empty() {
                bail!("Enter Username and Password for ExpressTURN");
            }
            let mut servers = default_stun_servers();
            for url in [
                "turn:free.expressturn.com:3478",
                "turn:free.expressturn.com:80",
                "turn:free.expressturn.com:443?transport=tcp",
                "turns:free.expressturn.com:443?transport=tcp",
            ] {
                servers.push(IceServerConfig {
                    urls: vec![url.to_string()],
                    username: Some(user.to_string()),
                    credential: Some(pwd.to_string()),
                });
            }
            Ok((
                servers,
                "ExpressTURN active (UDP/TCP 3478, 80, 443 + TURNS)".to_string(),
            ))
        }
        TurnMode::Custom => {
            let raw_json = settings.custom_json.trim();
            if raw_json.is_empty() {
                bail!("Paste a JSON iceServers array");
            }
            let parsed: Value =
                serde_json::from_str(raw_json).map_err(|e| anyhow!("JSON syntax error: {e}"))?;
            let mut servers = validate_ice_servers_json(&parsed)?;
            if !has_stun_server(&servers) {
                let mut with_stun = default_stun_servers();
                with_stun.append(&mut servers);
                with_stun.truncate(MAX_ICE_SERVERS);
                servers = with_stun;
            }
            let count = servers.len();
            Ok((
                servers,
                format!("Custom TURN JSON applied ({count} servers)"),
            ))
        }
        TurnMode::Cloudflare => bail!("Cloudflare TURN requires an async HTTP request"),
    }
}

pub async fn resolve_ice_servers(
    settings: &TurnSettings,
    cf_timeout_secs: u64,
) -> Result<(Vec<IceServerConfig>, String)> {
    if settings.mode == TurnMode::Cloudflare {
        let servers = fetch_cloudflare_turn_credentials(
            &settings.cloudflare_token_id,
            &settings.cloudflare_api_token,
            cf_timeout_secs,
        )
        .await?;
        return Ok((
            servers,
            "Cloudflare Calls TURN: fresh 24h credentials fetched".to_string(),
        ));
    }
    resolve_local_modes(settings)
}

/// Удобный вызов из фонового потока UI (`std::thread::spawn`) без внешнего Tokio runtime.
pub fn resolve_ice_servers_blocking(
    settings: &TurnSettings,
    cf_timeout_secs: u64,
) -> Result<(Vec<IceServerConfig>, String)> {
    if settings.mode != TurnMode::Cloudflare {
        return resolve_local_modes(settings);
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow!("Failed to create Cloudflare TURN runtime: {e}"))?;
    rt.block_on(resolve_ice_servers(settings, cf_timeout_secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opvs_core::TURN_SECRET_MASK;

    #[test]
    fn default_pool_contains_stun_and_openrelay_turn() {
        let servers = default_ice_servers();
        assert_eq!(servers.len(), 4);
        assert!(has_stun_server(&servers));
        assert!(servers
            .iter()
            .any(|s| s.urls.iter().any(|u| u.starts_with("turn:"))));
        assert!(!servers.iter().any(|s| {
            s.urls
                .iter()
                .any(|u| u.starts_with("turns:") || u.contains("transport=tcp"))
        }));
    }

    #[test]
    fn expressturn_builds_all_transports_and_rejects_empty_creds() {
        let empty = TurnSettings {
            mode: TurnMode::ExpressTurn,
            ..Default::default()
        };
        assert!(resolve_ice_servers_blocking(&empty, 5).is_err());

        let valid = TurnSettings {
            mode: TurnMode::ExpressTurn,
            expressturn_user: "alice".into(),
            expressturn_pass: "secret".into(),
            ..Default::default()
        };
        let (servers, _) = resolve_ice_servers_blocking(&valid, 5).unwrap();
        assert_eq!(servers.len(), 6);
        assert!(servers
            .iter()
            .any(|s| s.urls[0].contains("free.expressturn.com:443?transport=tcp")));
    }

    #[test]
    fn custom_json_accepts_string_and_array_urls_and_rejects_bad_scheme() {
        let good = TurnSettings {
            mode: TurnMode::Custom,
            custom_json: r#"[
                {"urls": "turn:relay.example.org:3478", "username": "u", "credential": "p"},
                {"urls": ["turns:relay.example.org:443?transport=tcp"]}
            ]"#
            .into(),
            ..Default::default()
        };
        let (servers, _) = resolve_ice_servers_blocking(&good, 5).unwrap();
        assert!(has_stun_server(&servers));
        assert_eq!(servers.len(), 4); // 2 дефолтных STUN + 2 пользовательских TURN

        let bad = TurnSettings {
            mode: TurnMode::Custom,
            custom_json: r#"[{"urls": "https://evil.example.org"}]"#.into(),
            ..Default::default()
        };
        assert!(resolve_ice_servers_blocking(&bad, 5).is_err());
    }

    #[test]
    fn secret_mask_preserves_saved_credentials() {
        let prev = TurnSettings {
            mode: TurnMode::Cloudflare,
            expressturn_user: "user1".into(),
            expressturn_pass: "real_pass".into(),
            cloudflare_token_id: "cf_id_1234".into(),
            cloudflare_api_token: "real_cf_token".into(),
            custom_json: String::new(),
        };
        let masked = prev.masked();
        assert_eq!(masked.expressturn_pass, TURN_SECRET_MASK);
        assert_eq!(masked.cloudflare_api_token, TURN_SECRET_MASK);

        let merged = masked.merge_preserving_secrets(&prev);
        assert_eq!(merged.expressturn_pass, "real_pass");
        assert_eq!(merged.cloudflare_api_token, "real_cf_token");
    }

    #[test]
    fn validate_ice_servers_rejects_oversized_or_malformed() {
        let too_many: Vec<IceServerConfig> = (0..25)
            .map(|i| IceServerConfig {
                urls: vec![format!("stun:stun{i}.example.org:3478")],
                username: None,
                credential: None,
            })
            .collect();
        assert!(validate_ice_servers(&too_many).is_err());

        let with_space = vec![IceServerConfig {
            urls: vec!["turn:bad host:3478".into()],
            username: None,
            credential: None,
        }];
        assert!(validate_ice_servers(&with_space).is_err());
    }
}
