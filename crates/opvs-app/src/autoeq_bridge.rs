use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use mod_audio::{
    parse_autoeq_index_md, parse_autoeq_txt, search_autoeq_entries, AutoEqCatalogCache,
    AutoEqCatalogEntry, AUTOEQ_CACHE_FORMAT_VERSION, AUTOEQ_INDEX_URL, AUTOEQ_MAX_SEARCH_RESULTS,
};
use reqwest::header::{HeaderMap, ETAG, IF_NONE_MATCH};
use reqwest::{Client, StatusCode};
use tracing::{info, warn};

const AUTOEQ_USER_AGENT: &str = "OPVS/0.9 (+https://github.com/jaakkopasanen/AutoEq)";
const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROFILE_BYTES: usize = 128 * 1024;
const MAX_ETAG_LEN: usize = 256;
const CONNECT_TIMEOUT_SEC: u64 = 10;
const REQUEST_TIMEOUT_SEC: u64 = 20;

/// Результат фоновой загрузки индекса или одного профиля AutoEQ.
pub(crate) enum AutoEqCatalogEvent {
    IndexUpdated {
        cache: AutoEqCatalogCache,
    },
    IndexNotModified {
        etag: Option<String>,
        updated_at_unix: u64,
    },
    IndexError {
        message: String,
    },
    ProfileDownloaded {
        profile_name: String,
        raw_txt: String,
        band_count: usize,
        preamp_db: f32,
    },
    ProfileError {
        profile_name: String,
        message: String,
    },
}

/// Состояние встроенного каталога AutoEQ на главном потоке UI.
pub(crate) struct AutoEqCatalogState {
    cache: AutoEqCatalogCache,
    cache_path: PathBuf,
    loaded_from_disk: bool,
    pub(crate) open: bool,
    pub(crate) busy_index: bool,
    pub(crate) busy_profile: bool,
    pub(crate) query: String,
    pub(crate) downloading_rel_path: String,
}

impl AutoEqCatalogState {
    /// Ленивая инициализация: `opvs_autoeq_cache.json` читается с диска только при первом открытии каталога.
    pub(crate) fn load(cache_path: PathBuf) -> Self {
        Self {
            cache: AutoEqCatalogCache::default(),
            cache_path,
            loaded_from_disk: false,
            open: false,
            busy_index: false,
            busy_profile: false,
            query: String::new(),
            downloading_rel_path: String::new(),
        }
    }

    pub(crate) fn ensure_loaded(&mut self) {
        if self.loaded_from_disk {
            return;
        }
        self.loaded_from_disk = true;
        let cache = AutoEqCatalogCache::load_or_default(&self.cache_path);
        if !cache.entries.is_empty() {
            info!(
                path = %self.cache_path.display(),
                entries = cache.entries.len(),
                has_etag = cache.etag.is_some(),
                "Loaded AutoEQ catalog cache (lazy)"
            );
            self.cache = cache;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cache.entries.is_empty()
    }

    pub(crate) fn entry_count(&self) -> usize {
        self.cache.entries.len()
    }

    pub(crate) fn etag(&self) -> Option<String> {
        self.cache.etag.clone()
    }

    pub(crate) fn search(&self, query: &str) -> Vec<&AutoEqCatalogEntry> {
        search_autoeq_entries(&self.cache.entries, query, AUTOEQ_MAX_SEARCH_RESULTS)
    }

    pub(crate) fn find_by_rel_path(&self, rel_path: &str) -> Option<&AutoEqCatalogEntry> {
        let target = rel_path.trim();
        if target.is_empty() {
            return None;
        }
        self.cache.entries.iter().find(|e| e.rel_path == target)
    }

    pub(crate) fn apply_updated_cache(&mut self, cache: AutoEqCatalogCache) {
        self.loaded_from_disk = true;
        self.cache = cache;
    }

    pub(crate) fn mark_not_modified(&mut self, etag: Option<String>, updated_at_unix: u64) {
        let etag_changed = etag.is_some() && etag != self.cache.etag;
        if let Some(tag) = etag {
            self.cache.etag = Some(tag);
        }
        self.cache.updated_at_unix = updated_at_unix;
        if etag_changed {
            if let Err(err) = self.cache.save_atomic(&self.cache_path) {
                warn!(error = %err, "Failed to persist refreshed AutoEQ ETag");
            }
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn build_http_client() -> Result<Client> {
    Client::builder()
        .user_agent(AUTOEQ_USER_AGENT)
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SEC))
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SEC))
        .build()
        .context("HTTP client init failed")
}

fn extract_etag(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(ETAG)?.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > MAX_ETAG_LEN {
        return None;
    }
    Some(raw.to_string())
}

fn validate_response_len(len: usize, max_bytes: usize, label: &str) -> Result<()> {
    if len > max_bytes {
        bail!("{label} exceeds size limit ({len} > {max_bytes} bytes)");
    }
    Ok(())
}

fn decode_utf8_text(bytes: &[u8], label: &str) -> Result<String> {
    let s =
        std::str::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{label} is not valid UTF-8"))?;
    Ok(s.strip_prefix('\u{feff}').unwrap_or(s).to_string())
}

async fn read_bounded_utf8(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            bail!("{label} exceeds size limit ({cl} > {max_bytes} bytes)");
        }
    }
    let init_cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or(0)
        .min(64 * 1024);
    let mut body = Vec::with_capacity(init_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("Failed to read {label} body"))?
    {
        validate_response_len(body.len().saturating_add(chunk.len()), max_bytes, label)?;
        body.extend_from_slice(&chunk);
    }
    decode_utf8_text(&body, label)
}

async fn fetch_index_async(
    cached_etag: Option<String>,
    cache_path: PathBuf,
) -> Result<AutoEqCatalogEvent> {
    let client = build_http_client()?;
    let mut req = client.get(AUTOEQ_INDEX_URL);
    if let Some(etag) = cached_etag.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.header(IF_NONE_MATCH, etag);
    }

    let resp = req.send().await.context("AutoEQ index request failed")?;
    let status = resp.status();
    let new_etag = extract_etag(resp.headers());

    if status == StatusCode::NOT_MODIFIED {
        info!("AutoEQ catalog index unchanged (HTTP 304)");
        return Ok(AutoEqCatalogEvent::IndexNotModified {
            etag: new_etag,
            updated_at_unix: unix_now(),
        });
    }
    if !status.is_success() {
        bail!("HTTP {status}");
    }

    let markdown = read_bounded_utf8(resp, MAX_INDEX_BYTES, "AutoEQ INDEX.md").await?;
    let entries = parse_autoeq_index_md(&markdown);
    if entries.is_empty() {
        bail!("Parsed 0 entries from AutoEQ INDEX.md");
    }

    let cache = AutoEqCatalogCache {
        format_version: AUTOEQ_CACHE_FORMAT_VERSION,
        etag: new_etag,
        updated_at_unix: unix_now(),
        entries,
    };
    cache
        .save_atomic(&cache_path)
        .context("Failed to save AutoEQ cache")?;
    info!(
        path = %cache_path.display(),
        entries = cache.entries.len(),
        has_etag = cache.etag.is_some(),
        "Updated AutoEQ catalog cache"
    );
    Ok(AutoEqCatalogEvent::IndexUpdated { cache })
}

async fn fetch_profile_async(entry: AutoEqCatalogEntry) -> Result<AutoEqCatalogEvent> {
    let Some((primary_url, fallback_url)) = entry.parametric_eq_urls() else {
        bail!("Invalid AutoEQ entry path");
    };
    let client = build_http_client()?;

    let mut resp = client
        .get(&primary_url)
        .send()
        .await
        .context("AutoEQ profile request failed")?;
    if resp.status() == StatusCode::NOT_FOUND {
        if let Some(fb_url) = fallback_url.as_deref() {
            resp = client
                .get(fb_url)
                .send()
                .await
                .context("AutoEQ fallback profile request failed")?;
        }
    }
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }

    let profile_name = entry.profile_name();
    let raw_txt = read_bounded_utf8(resp, MAX_PROFILE_BYTES, "ParametricEQ.txt").await?;
    let parsed = parse_autoeq_txt(&profile_name, &raw_txt)?;
    let band_count = parsed.to_lavfi_filters().len();
    let preamp_db = parsed.effective_preamp_db();
    if band_count == 0 {
        bail!("Profile contains no active EQ bands");
    }

    info!(
        profile = %parsed.name,
        bands = band_count,
        preamp_db,
        "Downloaded AutoEQ profile"
    );
    Ok(AutoEqCatalogEvent::ProfileDownloaded {
        profile_name: parsed.name,
        raw_txt,
        band_count,
        preamp_db,
    })
}

fn spawn_async_task<F, E>(name: &str, fut: F, on_error: E)
where
    F: std::future::Future<Output = ()> + Send + 'static,
    E: Fn(String) + Send + Sync + 'static,
{
    let on_error = std::sync::Arc::new(on_error);
    let on_err_thread = std::sync::Arc::clone(&on_error);
    if let Err(err) = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    warn!("Failed to build Tokio runtime for AutoEQ task: {err}");
                    on_err_thread(format!("Runtime init failed: {err}"));
                    return;
                }
            };
            rt.block_on(fut);
        })
    {
        warn!("Failed to spawn AutoEQ worker thread: {err}");
        on_error(format!("Thread spawn failed: {err}"));
    }
}

/// Запускает фоновое обновление индекса AutoEQ (`results/INDEX.md`) с `If-None-Match`.
pub(crate) fn request_index_fetch(
    cached_etag: Option<String>,
    cache_path: PathBuf,
    tx: Sender<AutoEqCatalogEvent>,
) {
    let tx_err = tx.clone();
    spawn_async_task(
        "opvs-autoeq-index",
        async move {
            let ev = match fetch_index_async(cached_etag, cache_path).await {
                Ok(event) => event,
                Err(err) => {
                    warn!(error = %err, "AutoEQ catalog index fetch failed");
                    AutoEqCatalogEvent::IndexError {
                        message: format!("{err}"),
                    }
                }
            };
            let _ = tx.send(ev);
        },
        move |message| {
            let _ = tx_err.send(AutoEqCatalogEvent::IndexError { message });
        },
    );
}

/// Запускает фоновую загрузку одного выбранного `ParametricEQ.txt`.
pub(crate) fn request_profile_download(entry: AutoEqCatalogEntry, tx: Sender<AutoEqCatalogEvent>) {
    let profile_name = entry.profile_name();
    let profile_name_err = profile_name.clone();
    let tx_err = tx.clone();
    spawn_async_task(
        "opvs-autoeq-fetch",
        async move {
            let ev = match fetch_profile_async(entry).await {
                Ok(event) => event,
                Err(err) => {
                    warn!(profile = %profile_name, error = %err, "AutoEQ profile download failed");
                    AutoEqCatalogEvent::ProfileError {
                        profile_name,
                        message: format!("{err}"),
                    }
                }
            };
            let _ = tx.send(ev);
        },
        move |message| {
            let _ = tx_err.send(AutoEqCatalogEvent::ProfileError {
                profile_name: profile_name_err.clone(),
                message,
            });
        },
    );
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn extract_etag_handles_strong_weak_empty_and_oversized() {
        let mut h = HeaderMap::new();
        assert_eq!(extract_etag(&h), None);

        h.insert(ETAG, HeaderValue::from_static("W/\"abc-123\""));
        assert_eq!(extract_etag(&h).as_deref(), Some("W/\"abc-123\""));

        h.insert(ETAG, HeaderValue::from_static("   "));
        assert_eq!(extract_etag(&h), None);

        let too_long = "x".repeat(MAX_ETAG_LEN + 1);
        h.insert(ETAG, HeaderValue::from_str(&too_long).unwrap());
        assert_eq!(extract_etag(&h), None);
    }

    #[test]
    fn bounded_utf8_strips_bom_and_rejects_oversized_or_binary() {
        assert!(validate_response_len(1024, 1024, "test").is_ok());
        assert!(validate_response_len(1025, 1024, "test").is_err());

        let with_bom = b"\xEF\xBB\xBFPreamp: -4 dB";
        assert_eq!(decode_utf8_text(with_bom, "test").unwrap(), "Preamp: -4 dB");
        assert!(decode_utf8_text(b"\xFF\xFE\x00", "test").is_err());
    }

    #[test]
    fn catalog_state_tracks_updates_lookup_and_not_modified() {
        let mut st = AutoEqCatalogState {
            cache: AutoEqCatalogCache::default(),
            cache_path: PathBuf::from("opvs_autoeq_cache.json"),
            loaded_from_disk: true,
            open: false,
            busy_index: false,
            busy_profile: false,
            query: String::new(),
            downloading_rel_path: String::new(),
        };
        assert!(st.is_empty());

        let cache = AutoEqCatalogCache {
            format_version: AUTOEQ_CACHE_FORMAT_VERSION,
            etag: Some("\"v1\"".into()),
            updated_at_unix: 100,
            entries: vec![AutoEqCatalogEntry::new(
                "Sennheiser HD 600".into(),
                "oratory1990".into(),
                "oratory1990/over-ear/Sennheiser HD 600".into(),
            )],
        };
        st.apply_updated_cache(cache);
        assert_eq!(st.entry_count(), 1);
        assert_eq!(st.etag().as_deref(), Some("\"v1\""));
        assert!(st
            .find_by_rel_path("oratory1990/over-ear/Sennheiser HD 600")
            .is_some());
        assert_eq!(st.search("hd 600").len(), 1);

        st.mark_not_modified(None, 200);
        assert_eq!(st.etag().as_deref(), Some("\"v1\""));
        assert_eq!(st.cache.updated_at_unix, 200);
    }
}
