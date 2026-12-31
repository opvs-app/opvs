use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use opvs_core::{
    MediaAction, MediaItem, MediaKind, MediaProvider, ProviderFuture, ProviderInfo, SearchCancel,
    SearchRequest,
};
use serde_json::Value;
use tokio::sync::oneshot;
use tracing::warn;

use crate::api::validate_http_url;
use crate::manifest::validate_plugin_id;

const MAX_PROVIDER_ITEMS: usize = 100;
const MIN_PLUGIN_PRIORITY: u16 = 50;
const MAX_PLUGIN_PRIORITY: u16 = 900;
const DEFAULT_PLUGIN_PRIORITY: u16 = 100;
const MAX_PLUGIN_SCORE: u32 = 90_000;

/// RPC-запрос от `MediaProviderRegistry` к выделенному потоку Luau-плагина.
#[derive(Debug)]
pub enum ProviderCall {
    Search {
        provider_id: String,
        query: String,
        limit: usize,
        cancel: SearchCancel,
        reply: oneshot::Sender<Result<Vec<MediaItem>>>,
    },
    HomeFeed {
        provider_id: String,
        limit: usize,
        cancel: SearchCancel,
        reply: oneshot::Sender<Result<Vec<MediaItem>>>,
    },
}

pub type ProviderDispatcher = Arc<dyn Fn(ProviderCall) -> Result<()> + Send + Sync>;

/// Обёртка `MediaProvider`, пересылающая запросы Омнибокса в актор Luau-плагина.
pub struct LuaMediaProvider {
    info: ProviderInfo,
    enabled: Arc<AtomicBool>,
    dispatch: ProviderDispatcher,
}

impl LuaMediaProvider {
    pub fn new(info: ProviderInfo, enabled: Arc<AtomicBool>, dispatch: ProviderDispatcher) -> Self {
        Self {
            info,
            enabled,
            dispatch,
        }
    }
}

impl MediaProvider for LuaMediaProvider {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn search<'a>(&'a self, req: SearchRequest) -> ProviderFuture<'a, Vec<MediaItem>> {
        let provider_id = self.info.id.clone();
        let enabled = Arc::clone(&self.enabled);
        let dispatch = Arc::clone(&self.dispatch);

        Box::pin(async move {
            if req.cancel.is_cancelled() || !enabled.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }

            let (tx, rx) = oneshot::channel();
            dispatch(ProviderCall::Search {
                provider_id,
                query: req.query,
                limit: req.limit.clamp(1, MAX_PROVIDER_ITEMS),
                cancel: req.cancel.clone(),
                reply: tx,
            })?;

            let res = rx
                .await
                .map_err(|_| anyhow!("воркер плагина завершил работу до ответа search"))?;

            if req.cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            res
        })
    }

    fn home_feed<'a>(
        &'a self,
        limit: usize,
        cancel: SearchCancel,
    ) -> ProviderFuture<'a, Vec<MediaItem>> {
        let provider_id = self.info.id.clone();
        let enabled = Arc::clone(&self.enabled);
        let dispatch = Arc::clone(&self.dispatch);

        Box::pin(async move {
            if cancel.is_cancelled() || !enabled.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }

            let (tx, rx) = oneshot::channel();
            dispatch(ProviderCall::HomeFeed {
                provider_id,
                limit: limit.clamp(1, MAX_PROVIDER_ITEMS),
                cancel: cancel.clone(),
                reply: tx,
            })?;

            let res = rx
                .await
                .map_err(|_| anyhow!("воркер плагина завершил работу до ответа home_feed"))?;

            if cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            res
        })
    }
}

fn trim_chars(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

fn get_str<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str).map(str::trim)
}

fn is_reserved_prefix(prefix_no_colon: &str) -> bool {
    matches!(
        prefix_no_colon,
        "loc" | "web" | "http" | "https" | "file" | "magnet" | "rtsp" | "rtmp"
    )
}

fn sanitize_prefix(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches(':').to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 16 {
        bail!("префикс провайдера слишком длинный (макс. 16 символов)");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        bail!("префикс провайдера допускает только [a-z0-9_-]");
    }
    if is_reserved_prefix(&trimmed) {
        bail!("префикс '{trimmed}:' зарезервирован системой");
    }
    Ok(format!("{trimmed}:"))
}

fn sanitize_icon_id(raw: Option<&str>) -> String {
    let Some(val) = raw else {
        return "search".to_string();
    };
    let clean = val.trim().to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 32
        || !clean
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return "search".to_string();
    }
    clean
}

/// Разбирает описание провайдера из Luau-таблицы в безопасный `ProviderInfo`.
pub fn parse_provider_info(
    plugin_id: &str,
    raw: &Value,
    has_search_fn: bool,
    has_home_feed_fn: bool,
) -> Result<ProviderInfo> {
    let map = raw
        .as_object()
        .ok_or_else(|| anyhow!("спецификация провайдера должна быть таблицей"))?;

    let canonical_plugin_id = validate_plugin_id(plugin_id)?;
    let id = match get_str(map, "id").filter(|s| !s.is_empty()) {
        Some(explicit) => {
            let valid = validate_plugin_id(explicit)?;
            let owns_id = valid == canonical_plugin_id
                || valid
                    .strip_prefix(&canonical_plugin_id)
                    .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'));
            if !owns_id {
                bail!(
                        "id провайдера '{valid}' должен совпадать с '{canonical_plugin_id}' или начинаться с '{canonical_plugin_id}-'/'{canonical_plugin_id}_'"
                    );
            }
            valid
        }
        None => canonical_plugin_id,
    };

    let fallback_name = get_str(map, "name")
        .filter(|s| !s.is_empty())
        .unwrap_or(&id);
    let name_ru = trim_chars(
        get_str(map, "name_ru")
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name),
        48,
    );
    let name_en = trim_chars(
        get_str(map, "name_en")
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name),
        48,
    );

    let prefix = match get_str(map, "prefix") {
        Some(p) => sanitize_prefix(p)?,
        None => String::new(),
    };

    let fallback_ph = get_str(map, "placeholder").unwrap_or("");
    let placeholder_ru = trim_chars(
        get_str(map, "placeholder_ru")
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_ph),
        128,
    );
    let placeholder_en = trim_chars(
        get_str(map, "placeholder_en")
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_ph),
        128,
    );

    let priority = map
        .get("priority")
        .and_then(Value::as_u64)
        .map(|p| (p as u16).clamp(MIN_PLUGIN_PRIORITY, MAX_PLUGIN_PRIORITY))
        .unwrap_or(DEFAULT_PLUGIN_PRIORITY);

    let is_local = map
        .get("is_local")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let explicit_only = map
        .get("explicit_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(ProviderInfo {
        id,
        name_ru,
        name_en,
        icon_id: sanitize_icon_id(get_str(map, "icon_id")),
        prefix,
        placeholder_ru,
        placeholder_en,
        supports_search: has_search_fn,
        supports_home_feed: has_home_feed_fn,
        is_local,
        explicit_only,
        priority,
    })
}

fn parse_media_kind(raw: Option<&str>) -> MediaKind {
    match raw.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("audio") => MediaKind::Audio,
        Some("stream") => MediaKind::Stream,
        Some("channel") => MediaKind::Channel,
        Some("playlist") => MediaKind::Playlist,
        Some("web_app") | Some("webapp") => MediaKind::WebApp,
        Some("web_page") | Some("webpage") => MediaKind::WebPage,
        _ => MediaKind::Video,
    }
}

fn validate_native_uri(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        bail!("PlayNative uri пустой или превышает 4096 байт");
    }
    if trimmed.chars().any(|c| c.is_control()) {
        bail!("PlayNative uri содержит управляющие символы");
    }
    Ok(trimmed.to_string())
}

fn validate_command_name(raw: &str) -> Result<String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 64 {
        bail!("имя команды плагина должно быть длиной 1..64 символов");
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("имя команды плагина допускает только [a-z0-9_.-]");
    }
    Ok(clean)
}

fn parse_media_action(
    plugin_id: &str,
    provider_id: &str,
    map: &serde_json::Map<String, Value>,
) -> Result<MediaAction> {
    if let Some(action_obj) = map.get("action").and_then(Value::as_object) {
        let kind = get_str(action_obj, "type")
            .unwrap_or("")
            .to_ascii_lowercase();
        return match kind.as_str() {
            "play_native" => {
                let uri = get_str(action_obj, "uri")
                    .ok_or_else(|| anyhow!("action.play_native требует поле uri"))?;
                Ok(MediaAction::PlayNative {
                    uri: validate_native_uri(uri)?,
                })
            }
            "open_web" => {
                let url = get_str(action_obj, "url")
                    .ok_or_else(|| anyhow!("action.open_web требует поле url"))?;
                Ok(MediaAction::OpenWeb {
                    url: validate_http_url(url)?,
                })
            }
            "open_feed" => {
                let target_provider = get_str(action_obj, "provider_id")
                    .filter(|s| !s.is_empty())
                    .unwrap_or(provider_id);
                let feed_id = get_str(action_obj, "feed_id")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("action.open_feed требует поле feed_id"))?;
                Ok(MediaAction::OpenFeed {
                    provider_id: trim_chars(target_provider, 64),
                    feed_id: trim_chars(feed_id, 256),
                })
            }
            "plugin_command" => {
                let cmd = get_str(action_obj, "command")
                    .ok_or_else(|| anyhow!("action.plugin_command требует поле command"))?;
                let arg = get_str(action_obj, "arg").unwrap_or("");
                Ok(MediaAction::PluginCommand {
                    plugin_id: plugin_id.to_string(),
                    command: validate_command_name(cmd)?,
                    arg: trim_chars(arg, 4096),
                })
            }
            other => bail!("неизвестный тип action '{other}'"),
        };
    }

    // Удобные сокращения для Lua-скриптов: command(+arg), uri / play_uri, url / web_url
    if let Some(cmd) = get_str(map, "command").filter(|s| !s.is_empty()) {
        let arg = get_str(map, "arg").unwrap_or("");
        return Ok(MediaAction::PluginCommand {
            plugin_id: plugin_id.to_string(),
            command: validate_command_name(cmd)?,
            arg: trim_chars(arg, 4096),
        });
    }
    if let Some(uri) = get_str(map, "uri")
        .or_else(|| get_str(map, "play_uri"))
        .filter(|s| !s.is_empty())
    {
        return Ok(MediaAction::PlayNative {
            uri: validate_native_uri(uri)?,
        });
    }
    if let Some(url) = get_str(map, "url")
        .or_else(|| get_str(map, "web_url"))
        .filter(|s| !s.is_empty())
    {
        return Ok(MediaAction::OpenWeb {
            url: validate_http_url(url)?,
        });
    }

    bail!("элемент MediaItem не содержит action, command, uri или url")
}

/// Преобразует JSON-значение из Luau (`search` / `home_feed`) в валидированный список `MediaItem`.
pub fn parse_media_items(
    plugin_id: &str,
    provider_id: &str,
    raw: Value,
    limit: usize,
) -> Result<Vec<MediaItem>> {
    let arr = match raw {
        Value::Null => return Ok(Vec::new()),
        // Пустая Lua-таблица `{}` сериализуется mlua в пустой JSON-объект `{}`
        Value::Object(map) if map.is_empty() => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => bail!("провайдер '{provider_id}' должен возвращать список таблиц MediaItem"),
    };

    let cap = limit.clamp(1, MAX_PROVIDER_ITEMS);
    let mut out = Vec::with_capacity(arr.len().min(cap));

    for (idx, entry) in arr.into_iter().enumerate() {
        if out.len() >= cap {
            break;
        }
        let Some(map) = entry.as_object() else {
            warn!(
                provider = provider_id,
                idx, "Пропущен элемент MediaItem: не таблица"
            );
            continue;
        };

        let title = match get_str(map, "title").filter(|s| !s.is_empty()) {
            Some(t) => trim_chars(t, 256),
            None => {
                warn!(
                    provider = provider_id,
                    idx, "Пропущен элемент MediaItem: пустой title"
                );
                continue;
            }
        };

        let action = match parse_media_action(plugin_id, provider_id, map) {
            Ok(a) => a,
            Err(err) => {
                warn!(
                    provider = provider_id,
                    idx, "Пропущен элемент MediaItem: {err}"
                );
                continue;
            }
        };

        let id = get_str(map, "id")
            .filter(|s| !s.is_empty())
            .map(|s| trim_chars(s, 256))
            .unwrap_or_else(|| format!("{provider_id}:{idx}:{title}"));

        let subtitle = trim_chars(get_str(map, "subtitle").unwrap_or(""), 256);
        let badge = trim_chars(get_str(map, "badge").unwrap_or(""), 16);

        let duration_sec = map
            .get("duration_sec")
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && *d >= 0.0);

        let thumbnail_url = get_str(map, "thumbnail_url").and_then(|u| validate_http_url(u).ok());

        let kind = parse_media_kind(get_str(map, "kind"));
        let score = map
            .get("score")
            .and_then(Value::as_u64)
            .map(|s| (s as u32).min(MAX_PLUGIN_SCORE))
            .unwrap_or(1_000);

        out.push(MediaItem {
            id,
            provider_id: provider_id.to_string(),
            title,
            subtitle,
            duration_sec,
            badge,
            thumbnail_url,
            kind,
            action,
            score,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_provider_info_and_protects_system_slots() {
        let info = parse_provider_info(
            "yt-dlp",
            &json!({
                "name": "yt-dlp",
                "prefix": "dl",
                "priority": 1,
                "icon_id": "download",
                "explicit_only": true
            }),
            true,
            false,
        )
        .unwrap();

        assert_eq!(info.id, "yt-dlp");
        assert_eq!(info.name_ru, "yt-dlp");
        assert_eq!(info.name_en, "yt-dlp");
        assert_eq!(info.prefix, "dl:");
        assert_eq!(info.icon_id, "download");
        assert!(info.explicit_only);
        assert_eq!(info.priority, MIN_PLUGIN_PRIORITY);
        assert!(info.supports_search);
        assert!(!info.supports_home_feed);

        assert!(parse_provider_info("ok", &json!({"id": "local"}), true, false).is_err());
        assert!(parse_provider_info("ok", &json!({"id": "other-mod"}), true, false).is_err());
        assert!(parse_provider_info("ok", &json!({"id": "ok-extra"}), true, false).is_ok());
        assert!(parse_provider_info("ok", &json!({"prefix": "loc:"}), true, false).is_err());
        assert!(parse_provider_info("ok", &json!({"prefix": "web"}), true, false).is_err());
    }

    #[test]
    fn parses_media_items_handles_empty_lua_table_commands_and_filters_unsafe_urls() {
        assert!(parse_media_items("demo", "demo", json!({}), 10)
            .unwrap()
            .is_empty());

        let raw = json!([
            {
                "id": "v1",
                                "title": "Sample OST",
                                "subtitle": "Sample Artist",
                                "uri": "https://cdn.example.com/sample.m3u8",
                                "kind": "audio",
                "duration_sec": 506.5,
                "badge": "FLAC",
                "score": 999999
            },
            {
                "title": "Bad JS Link",
                "url": "javascript:alert(1)"
            },
            {
                "title": "Safe Web",
                "action": { "type": "open_web", "url": "https://shikimori.one/animes/1" },
                "kind": "web_page"
            },
            {
                "title": "Download 1080p",
                "command": "download",
                "arg": "{\"fmt\":\"137+140\"}"
            }
        ]);

        let items = parse_media_items("yt-dlp", "yt-dlp", raw, 10).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id, "v1");
        assert_eq!(items[0].kind, MediaKind::Audio);
        assert_eq!(items[0].score, MAX_PLUGIN_SCORE);
        assert_eq!(
            items[0].action,
            MediaAction::PlayNative {
                uri: "https://cdn.example.com/sample.m3u8".into()
            }
        );
        assert_eq!(
            items[1].action,
            MediaAction::OpenWeb {
                url: "https://shikimori.one/animes/1".into()
            }
        );
        assert_eq!(
            items[2].action,
            MediaAction::PluginCommand {
                plugin_id: "yt-dlp".into(),
                command: "download".into(),
                arg: "{\"fmt\":\"137+140\"}".into(),
            }
        );
    }

    #[tokio::test]
    async fn lua_media_provider_forwards_search_and_respects_enabled_flag() {
        let info = parse_provider_info("demo", &json!({"name": "Demo"}), true, true).unwrap();
        let enabled = Arc::new(AtomicBool::new(true));
        let dispatch: ProviderDispatcher = Arc::new(|call| {
            match call {
                ProviderCall::Search {
                    provider_id,
                    query,
                    reply,
                    ..
                } => {
                    let _ = reply.send(Ok(vec![MediaItem {
                        id: "1".into(),
                        provider_id,
                        title: format!("Found {query}"),
                        subtitle: String::new(),
                        duration_sec: None,
                        badge: "LUA".into(),
                        thumbnail_url: None,
                        kind: MediaKind::Video,
                        action: MediaAction::PlayNative {
                            uri: "https://example.com/v.mp4".into(),
                        },
                        score: 1000,
                    }]));
                }
                ProviderCall::HomeFeed { reply, .. } => {
                    let _ = reply.send(Ok(Vec::new()));
                }
            }
            Ok(())
        });

        let provider = LuaMediaProvider::new(info, Arc::clone(&enabled), dispatch);
        let items = provider
            .search(SearchRequest {
                query: "sample".into(),
                limit: 5,
                cancel: SearchCancel::new(),
            })
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Found sample");

        enabled.store(false, Ordering::Release);
        assert!(!provider.is_enabled());
        let empty = provider
            .search(SearchRequest {
                query: "sample".into(),
                limit: 5,
                cancel: SearchCancel::new(),
            })
            .await
            .unwrap();
        assert!(empty.is_empty());
    }
}
