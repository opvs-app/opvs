use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use ::adblock::lists::{FilterSet, ParseOptions};
use ::adblock::request::Request;
use ::adblock::resources::{PermissionMask, Resource};
use ::adblock::Engine;
use opvs_shield_proxy::ExtendedRulesEngine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::shield::resources::{
    build_forgiving_cosmetic_css, download_resources_json_blocking,
    download_resources_json_conditional, load_resources_from_disk, parse_redirect_data_uri,
    PageShieldPlan, RedirectPayload, ResourcesFetchOutcome,
};
use crate::shield::transpiler::{transpile_adguard_to_ubo, TranspileStats};
use crate::shield::{infer_noop_kind, NoopKind, ShieldCounters, ShieldTelemetry};

pub const CLEAN_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/144.0.0.0 Safari/537.36";

const MAX_EXTENSION_ZIP_BYTES: usize = 100 * 1024 * 1024;
const MAX_EXTENSION_UNPACKED_BYTES: u64 = 350 * 1024 * 1024;
const MAX_EXTENSION_FILES: usize = 8192;
const MAX_GITHUB_API_BYTES: usize = 2 * 1024 * 1024;
const MAX_COSMETIC_SELECTORS: usize = 4096;
const ENGINE_CACHE_VERSION: u32 = 3;
const LIST_SECTION_PREFIX: &str = "! === OPVS_LIST: ";
const LIST_SECTION_SUFFIX: &str = " ===";

/// Встроенные правила OPVS Shield (работают сразу из коробки, даже оффлайн).
/// Аудиопотоки Spotify и YouTube player API здесь намеренно НЕ блокируются —
/// их безопасно перешивает транспортный Response Surgeon в `opvs-shield-proxy`.
const BUILTIN_UBO_RULES: &str = r#"
! Core Ad Networks
||doubleclick.net^
||googlesyndication.com^
||googleadservices.com^
||adservice.google.com^
||adservice.google.ru^
||pagead2.googlesyndication.com^
||an.yandex.ru^
||mc.yandex.ru^
||mc.yandex.md^
||mc.yandex.by^
||mc.yandex.kz^
||mc.yandex.ua^
||ads.adfox.ru^
||adfox.yandex.ru^
||yandexadexchange.net^
||yastatic.net/pcode/adfox/*
||adriver.ru^
||teads.tv^
||mgid.com^
||marketgid.com^
||trafficstars.com^
||exoclick.com^
||juicyads.com^
||propellerads.com^
||popads.net^
||popcash.net^
||adsterra.com^
||adbetnet.com^
! Video VAST / Preroll
/vast.xml
/vast/*
/preroll/*
/midroll/*
! Spotify Web ad audio CDN, telemetry & display slots
||adstudio-assets.scdn.co^
||adstudio.spotify.com^
||adeventtracker.spotify.com^
||ads-fa.spotify.com^
||ads-akp.spotify.com^
||analytics.spotify.com^
||crashdump.spotify.com^
||log.spotify.com^
||adclick.g.doubleclick.net^
||pubads.g.doubleclick.net^
||securepubads.g.doubleclick.net^
open.spotify.com##[data-testid="upgrade-button"]
open.spotify.com##[data-testid="ad-slot-container"]
open.spotify.com##[data-testid="billboard-ad"]
open.spotify.com##[data-testid="hpto-parent-container"]
open.spotify.com##[data-testid="ad-CompanionCard"]
open.spotify.com##[data-testid="in-app-message-banner"]
open.spotify.com##[aria-label="Advertisement"]
open.spotify.com##[aria-label="Реклама"]
open.spotify.com##.sponsor-container
! YouTube cosmetic cleanup
youtube.com##ytd-ad-slot-renderer
youtube.com##ytd-banner-promo-renderer
youtube.com##ytd-in-feed-ad-layout-renderer
youtube.com##ytd-promoted-sparkles-web-renderer
youtube.com##ytd-companion-slot-renderer
youtube.com###player-ads
youtube.com##.ytp-ad-overlay-container
! RU Cinema / Anime cosmetic cleanup
##[id^="yandex_rtb"]
##[class*="adfox"]
##[class*="adbetnet"]
##[class*="movie-ads"]
##[id*="movie-ads"]
##[class*="ad-overlay"]
"#;

const SAFE_DOMAINS: &[&str] = &[
    "localhost",
    "127.0.0.1",
    "broker.emqx.io",
    "broker.hivemq.com",
    "test.mosquitto.org",
    "cdn.jsdelivr.net",
    "unpkg.com",
    "cdnjs.cloudflare.com",
    "metered.ca",
    "github.com",
    "api.github.com",
    "raw.githubusercontent.com",
    "cloudflare.com",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockDecision {
    Allow,
    Redirect(RedirectPayload),
    ReplaceNoop(NoopKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockerKind {
    #[default]
    Builtin,
    Ubol,
    Adguard,
}

impl BlockerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Ubol => "ubol",
            Self::Adguard => "adguard",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Builtin => "OPVS Shield (Proxy + Rust)",
            Self::Ubol => "uBlock Origin Lite (MV3)",
            Self::Adguard => "AdGuard AdBlocker (MV3)",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "builtin" => Some(Self::Builtin),
            "ubol" => Some(Self::Ubol),
            "adguard" => Some(Self::Adguard),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdBlockStats {
    pub rules: usize,
    pub blocked: u64,
    pub active_blocker: BlockerKind,
    pub extension_path: Option<String>,
    pub whitelisted_hosts: usize,
    pub shield: ShieldTelemetry,
}

/// Итог проверки/обновления списков фильтров OPVS Shield.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdBlockUpdateOutcome {
    pub rules: usize,
    pub changed: bool,
    pub updated_lists: usize,
    pub unchanged_lists: usize,
    pub failed_lists: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EngineCacheMeta {
    version: u32,
    builtin_len: usize,
    ubo_len: u64,
    ubo_mtime_secs: u64,
    ubo_rules_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct HttpCacheMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    include_urls: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ListsHttpState {
    #[serde(default)]
    lists: BTreeMap<String, HttpCacheMeta>,
    #[serde(default)]
    resources: HttpCacheMeta,
}

struct AtomicFlagGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> AtomicFlagGuard<'a> {
    fn try_acquire(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self { flag })
    }
}

impl Drop for AtomicFlagGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

struct AdBlockInner {
    data_dir: PathBuf,
    engine: Mutex<Engine>,
    engine_io_lock: Mutex<()>,
    rules_updated_from_net: AtomicBool,
    extended_rules: RwLock<Arc<ExtendedRulesEngine>>,
    rules_total: AtomicUsize,
    whitelist: RwLock<HashSet<String>>,
    blocked_count: AtomicU64,
    shield: ShieldCounters,
    rules_load_started: AtomicBool,
    rules_ready: (Mutex<bool>, std::sync::Condvar),
    install_busy: AtomicBool,
    lists_update_busy: AtomicBool,
    active_blocker: Mutex<BlockerKind>,
    extension_path: Mutex<Option<String>>,
    loaded_extensions: Mutex<HashSet<String>>,
}

#[derive(Clone)]
pub struct AdBlockEngine {
    inner: Arc<AdBlockInner>,
}

fn write_file_atomic(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("opvs_tmp")
    );
    let tmp_path = path.with_file_name(tmp_name);
    if fs::write(&tmp_path, bytes).is_ok() && fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::write(path, bytes);
    }
}

fn trusted_parse_options() -> ParseOptions {
    ParseOptions {
        permissions: PermissionMask::from_bits(0xFF),
        ..ParseOptions::default()
    }
}

fn build_native_engine(extra_lists: &[String], resources: Vec<Resource>) -> (Engine, usize) {
    let mut filter_set = FilterSet::new(false);
    let opts = trusted_parse_options();

    let mut count = count_effective_lines(BUILTIN_UBO_RULES);
    filter_set.add_filter_list(BUILTIN_UBO_RULES.to_string(), opts);

    let mut transpiled = TranspileStats::default();
    for list in extra_lists {
        let (converted, st) = transpile_adguard_to_ubo(list);
        transpiled.add_assign(st);
        count += count_effective_lines(&converted);
        filter_set.add_filter_list(converted, opts);
    }

    if transpiled.total() > 0 {
        info!(
            scriptlets = transpiled.scriptlets,
            extended_css = transpiled.extended_css,
            style_rules = transpiled.style_rules,
            "OPVS Shield transpiled AdGuard rules to uBO syntax"
        );
    }

    let mut engine = Engine::new_with_filter_set(filter_set);
    if !resources.is_empty() {
        engine.use_resources(resources);
    }
    (engine, count)
}

fn file_fingerprint(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (meta.len(), mtime)
}

fn try_load_engine_cache(
    adblock_dir: &Path,
    expected_ubo_len: u64,
    expected_ubo_mtime: u64,
    resources: Vec<Resource>,
) -> Option<(Engine, usize)> {
    let meta_raw = fs::read_to_string(adblock_dir.join("engine.meta.json")).ok()?;
    let meta: EngineCacheMeta = serde_json::from_str(&meta_raw).ok()?;
    if meta.version != ENGINE_CACHE_VERSION
        || meta.builtin_len != BUILTIN_UBO_RULES.len()
        || meta.ubo_len != expected_ubo_len
        || meta.ubo_mtime_secs != expected_ubo_mtime
    {
        return None;
    }

    let bytes = fs::read(adblock_dir.join("engine.dat")).ok()?;
    if bytes.is_empty() {
        return None;
    }

    let mut engine = Engine::new_with_filter_set(FilterSet::new(false));
    engine.deserialize(&bytes).ok()?;
    if !resources.is_empty() {
        engine.use_resources(resources);
    }
    Some((engine, meta.ubo_rules_count))
}

fn save_engine_cache(
    adblock_dir: &Path,
    engine: &Engine,
    ubo_len: u64,
    ubo_mtime_secs: u64,
    ubo_rules_count: usize,
) {
    let _ = fs::create_dir_all(adblock_dir);
    let serialized = engine.serialize();
    write_file_atomic(&adblock_dir.join("engine.dat"), &serialized);

    let meta = EngineCacheMeta {
        version: ENGINE_CACHE_VERSION,
        builtin_len: BUILTIN_UBO_RULES.len(),
        ubo_len,
        ubo_mtime_secs,
        ubo_rules_count,
    };
    if let Ok(meta_json) = serde_json::to_string(&meta) {
        write_file_atomic(&adblock_dir.join("engine.meta.json"), meta_json.as_bytes());
    }
}

fn load_lists_http_state(adblock_dir: &Path) -> ListsHttpState {
    fs::read_to_string(adblock_dir.join("lists_state.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_lists_http_state(adblock_dir: &Path, state: &ListsHttpState) {
    if let Ok(json) = serde_json::to_string_pretty(state) {
        write_file_atomic(&adblock_dir.join("lists_state.json"), json.as_bytes());
    }
}

fn parse_cached_sections(raw: &str) -> HashMap<String, String> {
    let mut sections: HashMap<String, String> = HashMap::new();
    let mut current_url: Option<String> = None;
    let mut buf = String::new();

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix(LIST_SECTION_PREFIX) {
            if let Some(url) = rest.strip_suffix(LIST_SECTION_SUFFIX) {
                if let Some(prev_url) = current_url.take() {
                    sections.insert(prev_url, std::mem::take(&mut buf));
                }
                current_url = Some(url.trim().to_string());
                continue;
            }
        }
        if current_url.is_some() {
            buf.push_str(line);
            buf.push('\n');
        }
    }

    if let Some(prev_url) = current_url {
        sections.insert(prev_url, buf);
    }
    sections
}

fn join_list_sections(sections: &[(String, String)]) -> String {
    let total_len: usize = sections
        .iter()
        .map(|(u, body)| u.len() + body.len() + 32)
        .sum();
    let mut out = String::with_capacity(total_len);
    for (url, body) in sections {
        out.push_str(LIST_SECTION_PREFIX);
        out.push_str(url);
        out.push_str(LIST_SECTION_SUFFIX);
        out.push('\n');
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn count_effective_lines(raw: &str) -> usize {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('!') && !l.starts_with('['))
        .count()
}

fn extract_host_lower(url: &str) -> String {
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

impl AdBlockEngine {
    pub fn new(
        data_dir: PathBuf,
        active_blocker: BlockerKind,
        extension_path: Option<String>,
    ) -> Self {
        let (native_engine, base_rules) = build_native_engine(&[], Vec::new());
        let init_extended = Arc::new(ExtendedRulesEngine::from_filter_lists([BUILTIN_UBO_RULES]));
        let mut wl = HashSet::new();
        let wl_path = data_dir.join("adblock_whitelist.txt");
        if let Ok(raw) = fs::read_to_string(&wl_path) {
            for line in raw.lines() {
                let clean = extract_host_lower(line);
                if !clean.is_empty() {
                    wl.insert(clean);
                }
            }
        }

        let engine = Self {
            inner: Arc::new(AdBlockInner {
                data_dir,
                engine: Mutex::new(native_engine),
                engine_io_lock: Mutex::new(()),
                rules_updated_from_net: AtomicBool::new(false),
                extended_rules: RwLock::new(init_extended),
                rules_total: AtomicUsize::new(base_rules),
                whitelist: RwLock::new(wl),
                blocked_count: AtomicU64::new(0),
                shield: ShieldCounters::new(),
                rules_load_started: AtomicBool::new(false),
                rules_ready: (Mutex::new(false), std::sync::Condvar::new()),
                install_busy: AtomicBool::new(false),
                lists_update_busy: AtomicBool::new(false),
                active_blocker: Mutex::new(active_blocker),
                extension_path: Mutex::new(None),
                loaded_extensions: Mutex::new(HashSet::new()),
            }),
        };

        if let Some(raw_path) = extension_path {
            if let Some(valid) = engine.safe_ext_dir(&raw_path) {
                let clean = strip_unc_prefix(&valid);
                *engine
                    .inner
                    .extension_path
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(clean);
            }
        }
        engine
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub fn shield_counters(&self) -> &ShieldCounters {
        &self.inner.shield
    }

    pub fn is_lists_update_busy(&self) -> bool {
        self.inner.lists_update_busy.load(Ordering::Acquire)
    }

    /// Возвращает актуальный снимок движка расширенных правил (`$removeparam`, `$replace`, HTML).
    pub fn extended_rules(&self) -> Arc<ExtendedRulesEngine> {
        Arc::clone(
            &self
                .inner
                .extended_rules
                .read()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Фоновая предзагрузка движка OPVS Shield:
    /// 1. Мгновенно поднимает `data/adblock/engine.dat` (или компилирует `ubo_rules.txt` в кэш).
    /// 2. Подключает `data/adblock/resources.json` (скриптлеты `##+js(...)` и `$redirect`).
    /// 3. Если `resources.json` ещё нет на диске — тихо догружает его с GitHub и активирует на лету.
    fn mark_rules_ready(&self) {
        let (lock, cvar) = &self.inner.rules_ready;
        let mut ready = lock.lock().unwrap_or_else(|e| e.into_inner());
        *ready = true;
        cvar.notify_all();
    }

    /// Ждёт завершения фоновой загрузки 350k правил Shield (0 мс, если уже прогрет).
    pub fn wait_rules_ready(&self, timeout: Duration) -> bool {
        if self.active_blocker() != BlockerKind::Builtin {
            return true;
        }
        self.preload_rules_async();
        let (lock, cvar) = &self.inner.rules_ready;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = cvar
            .wait_timeout_while(guard, timeout, |ready| !*ready)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    pub fn preload_rules_async(&self) {
        if self.inner.rules_load_started.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.inner.rules_total.load(Ordering::Acquire) > count_effective_lines(BUILTIN_UBO_RULES)
        {
            self.mark_rules_ready();
            return;
        }
        let engine = self.clone();
        std::thread::spawn(move || {
            let from_disk = {
                let _io_guard = engine
                    .inner
                    .engine_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if engine.inner.rules_updated_from_net.load(Ordering::Acquire) {
                    engine.mark_rules_ready();
                    return;
                }

                let adblock_dir = engine.inner.data_dir.join("adblock");
                let ubo_cache = adblock_dir.join("ubo_rules.txt");
                let (ubo_len, ubo_mtime) = file_fingerprint(&ubo_cache);
                let (resources, from_disk) = load_resources_from_disk(&engine.inner.data_dir);
                let res_count = resources.len();

                let ubo_raw = fs::read_to_string(&ubo_cache)
                    .ok()
                    .filter(|s| !s.is_empty());

                let (built, ubo_count, from_cache) = if let Some((cached, cnt)) =
                    try_load_engine_cache(&adblock_dir, ubo_len, ubo_mtime, resources.clone())
                {
                    (cached, cnt, true)
                } else {
                    let extra_lists: Vec<String> = ubo_raw.iter().cloned().collect();
                    let (compiled, cnt) = build_native_engine(&extra_lists, resources);
                    save_engine_cache(&adblock_dir, &compiled, ubo_len, ubo_mtime, cnt);
                    (compiled, cnt, false)
                };

                let mut ext_engine = ExtendedRulesEngine::from_filter_lists([BUILTIN_UBO_RULES]);
                if let Some(ref raw) = ubo_raw {
                    ext_engine.add_filter_list(raw);
                }
                let ext_stats = ext_engine.stats();

                *engine
                    .inner
                    .engine
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = built;
                *engine
                    .inner
                    .extended_rules
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Arc::new(ext_engine);
                engine.inner.rules_total.store(ubo_count, Ordering::Release);
                engine.mark_rules_ready();

                info!(
                    rules = ubo_count,
                    resources = res_count,
                    removeparam = ext_stats.removeparam_rules,
                    replace = ext_stats.replace_rules,
                    html_filter = ext_stats.html_rules,
                    from_cache,
                    resources_from_disk = from_disk,
                    "OPVS Shield engine ready"
                );
                from_disk
            };

            // На первом старте без `resources.json` подтягиваем полный пакет uBO-скриптлетов в фоне
            if !from_disk {
                match download_resources_json_blocking(&engine.inner.data_dir, CLEAN_USER_AGENT) {
                    Ok(downloaded) => {
                        let count = downloaded.len();
                        let _io_guard = engine
                            .inner
                            .engine_io_lock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !engine.inner.rules_updated_from_net.load(Ordering::Acquire) {
                            engine
                                .inner
                                .engine
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .use_resources(downloaded);
                            info!(
                                resources = count,
                                "OPVS Shield downloaded and activated resources.json"
                            );
                        }
                    }
                    Err(err) => {
                        warn!("OPVS Shield: не удалось скачать resources.json ({err}), используем базовый набор");
                    }
                }
            }
        });
    }

    /// Полная оценка сетевого запроса для `opvs-shield-proxy` / `WebResourceRequested`:
    /// пропускает запросы при активном внешнем расширении или CORS preflight (`OPTIONS`),
    /// поддерживает нативные `$redirect` из `resources.json` и безопасные `200 OK` Noop-ответы.
    pub fn evaluate_request(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> BlockDecision {
        if self.active_blocker() != BlockerKind::Builtin {
            return BlockDecision::Allow;
        }
        if method.eq_ignore_ascii_case("OPTIONS") {
            return BlockDecision::Allow;
        }
        self.evaluate_builtin(url, source_url, resource_type, method)
    }

    fn evaluate_builtin(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> BlockDecision {
        let url_low = url.to_ascii_lowercase();
        let probe = url_low.split(['?', '#']).next().unwrap_or(url_low.as_str());
        let host = extract_host_lower(&url_low);

        if !host.is_empty() && SAFE_DOMAINS.iter().any(|d| host_matches(&host, d)) {
            return BlockDecision::Allow;
        }

        // Проверяем белый список по хосту текущей страницы (source_url)
        let source_host = extract_host_lower(source_url);
        if !source_host.is_empty() && self.is_host_whitelisted(&source_host) {
            return BlockDecision::Allow;
        }

        // HLS-манифесты не блокируем целиком — их чистит Response Surgeon (`strip_hls_ads`)
        if probe.ends_with(".m3u8") {
            return BlockDecision::Allow;
        }

        // Не ломаем встроенные видеоплееры (OK, Mail.ru, VK, Rutube, Дзен, Vimeo, Twitch)
        if !host.is_empty()
            && ((host_matches(&host, "ok.ru") && probe.contains("/videoembed"))
                || (host_matches(&host, "my.mail.ru")
                    && (probe.contains("/video/embed") || probe.contains("/+/video/meta/")))
                || ((host_matches(&host, "vk.com") || host_matches(&host, "vkvideo.ru"))
                    && probe.contains("/video_ext.php"))
                || (host_matches(&host, "rutube.ru") && probe.contains("/play/embed"))
                || (host_matches(&host, "dzen.ru") && probe.contains("/embed/"))
                || host_matches(&host, "player.vimeo.com")
                || host_matches(&host, "player.twitch.tv")
                || host_matches(&host, "youtube-nocookie.com"))
        {
            return BlockDecision::Allow;
        }

        // Не ломаем видеопоток, BotGuard / PO Token и вход в аккаунт Google/YouTube
        if !host.is_empty() {
            if host_matches(&host, "jnn-pa.googleapis.com")
                || host_matches(&host, "youtubei.googleapis.com")
                || host_matches(&host, "accounts.google.com")
                || (host_matches(&host, "google.com")
                    && (probe.contains("/js/th/")
                        || probe.contains("/js/bg/")
                        || probe.contains("/recaptcha/")))
                || (host_matches(&source_host, "youtube.com")
                    && (host_matches(&host, "gstatic.com")
                        || host_matches(&host, "ggpht.com")
                        || host_matches(&host, "yt3.googleusercontent.com")
                        || host_matches(&host, "fonts.googleapis.com")))
            {
                return BlockDecision::Allow;
            }
            if ["youtube.com", "googlevideo.com", "ytimg.com"]
                .iter()
                .any(|d| host_matches(&host, d))
                && !url_low.contains("doubleclick")
                && !url_low.contains("pagead")
                && !url_low.contains("ad_status")
                && !probe.contains("/api/stats/ads")
            {
                return BlockDecision::Allow;
            }
        }

        // Рекламные аудио/видео-ресурсы Spotify Web (незашифрованный `$media` -> `noop-1s.mp4`).
        // Настоящая музыка Spotify идёт зашифрованной через Widevine DRM по `fetch`/`xhr` (`MediaSource`).
        if !host.is_empty() {
            if host_matches(&host, "adstudio-assets.scdn.co")
                || host_matches(&host, "adstudio.spotify.com")
                || (host.contains("audio-sp-") && probe.contains("/mp3-ad/"))
            {
                return BlockDecision::ReplaceNoop(infer_noop_kind(url, resource_type));
            }

            let from_spotify = host_matches(&source_host, "spotify.com");
            if from_spotify && resource_type == "media" {
                let is_spotify_ad_media = (host_matches(&host, "scdn.co")
                    && (probe.contains("/mp3/")
                        || probe.contains("/mp3-ad/")
                        || probe.contains("/audio/")
                        || probe.ends_with(".mp4")
                        || probe.ends_with(".mp3")))
                    || (host_matches(&host, "spotifycdn.com")
                        && (probe.contains("/audio/")
                            || probe.contains("/mp3")
                            || probe.contains("/video/")
                            || probe.ends_with(".mp4")
                            || probe.ends_with(".mp3")))
                    || ((host.contains("audio-ak-spotify-com")
                        || host.contains("audio-sp-")
                        || host_matches(&host, "akamaized.net"))
                        && (probe.contains("/audio/")
                            || probe.contains("/mp3")
                            || probe.ends_with(".mp4")));
                if is_spotify_ad_media {
                    return BlockDecision::ReplaceNoop(NoopKind::MediaMp4);
                }
            }

            // Защита реальной музыки (`fetch`/`xhr`), UI-бандлов и обложек Spotify от чужих правил из ubo_rules.txt
            if host_matches(&host, "scdn.co")
                || host_matches(&host, "spotifycdn.com")
                || host.contains("audio-ak-spotify-com")
                || host.contains("audio-sp-")
            {
                return BlockDecision::Allow;
            }
            if host_matches(&host, "spotify.com")
                && (host.contains("spclient")
                    || host.contains("dealer")
                    || url_low.contains("/widevine")
                    || url_low.contains("/license")
                    || url_low.contains("/storage-resolve")
                    || url_low.contains("/seektable"))
            {
                return BlockDecision::Allow;
            }
        }

        // Нативный движок `adblock-rust` (uBlock Origin + EasyList + RuAdList + AdGuard Russian/Base,
        // с точными путями, типами ресурсов, `$redirect`, `1p`/`3p` и исключениями `@@`).
        let effective_source = if source_url.trim().is_empty() {
            url
        } else {
            source_url
        };
        let eff_method = if method.trim().is_empty() {
            "GET"
        } else {
            method
        };
        if let Ok(req) = Request::new(url, effective_source, resource_type, eff_method) {
            let guard = self.inner.engine.lock().unwrap_or_else(|e| e.into_inner());
            let res = guard.check_network_request(&req);
            if res.exception.is_some() && !res.important {
                return BlockDecision::Allow;
            }
            if let Some(ref redirect_uri) = res.redirect {
                if let Some(payload) = parse_redirect_data_uri(redirect_uri) {
                    if infer_noop_kind(url, resource_type) == NoopKind::VastXml
                        && !payload.content_type.to_ascii_lowercase().contains("xml")
                    {
                        return BlockDecision::ReplaceNoop(NoopKind::VastXml);
                    }
                    return BlockDecision::Redirect(payload);
                }
            }
            if res.filter.is_some() {
                return BlockDecision::ReplaceNoop(infer_noop_kind(url, resource_type));
            }
        }

        BlockDecision::Allow
    }

    /// Проверка сетевого запроса с учётом источника (`source_url`) и типа ресурса uBlock.
    pub fn check_request(&self, url: &str, source_url: &str, resource_type: &str) -> bool {
        !matches!(
            self.evaluate_builtin(url, source_url, resource_type, "GET"),
            BlockDecision::Allow
        )
    }

    /// Обратно-совместимая проверка по одному URL.
    pub fn is_blocked(&self, url: &str) -> bool {
        self.check_request(url, url, "other")
    }

    /// Возвращает дополнительные директивы `$csp=` для HTML-документов и `<iframe>` (`subdocument`).
    pub fn csp_directives(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> Option<String> {
        if self.active_blocker() != BlockerKind::Builtin {
            return None;
        }
        if resource_type != "document" && resource_type != "subdocument" {
            return None;
        }

        let host = extract_host_lower(url);
        if !host.is_empty() && SAFE_DOMAINS.iter().any(|d| host_matches(&host, d)) {
            return None;
        }
        if !host.is_empty() && self.is_host_whitelisted(&host) {
            return None;
        }

        let source_host = extract_host_lower(source_url);
        if !source_host.is_empty() && self.is_host_whitelisted(&source_host) {
            return None;
        }

        let effective_source = if source_url.trim().is_empty() {
            url
        } else {
            source_url
        };
        let eff_method = if method.trim().is_empty() {
            "GET"
        } else {
            method
        };

        let req = Request::new(url, effective_source, resource_type, eff_method).ok()?;
        let guard = self.inner.engine.lock().unwrap_or_else(|e| e.into_inner());
        let raw = guard.get_csp_directives(&req)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Собирает полный пакет защиты страницы (`PageShieldPlan`):
    /// - неубиваемый forgiving `:is(...)` CSS;
    /// - uBO-скриптлеты `##+js(...)` из `resources.json` (`injected_script`);
    /// - процедурные фильтры (`procedural_actions`: `:has-text`, `:upward`, `:remove`, `:style`).
    pub fn page_shield_plan(&self, page_url: &str) -> Option<PageShieldPlan> {
        if self.active_blocker() != BlockerKind::Builtin {
            return None;
        }
        let host = extract_host_lower(page_url);
        if host.is_empty() || self.is_host_whitelisted(&host) {
            return None;
        }
        let guard = self.inner.engine.lock().unwrap_or_else(|e| e.into_inner());
        let res = guard.url_cosmetic_resources(page_url);

        let mut selectors: Vec<String> = res
            .hide_selectors
            .into_iter()
            .filter(|s| !s.is_empty() && !s.contains('{') && !s.contains('}'))
            .collect();

        if host_matches(&host, "youtube.com") {
            selectors.extend(
                [
                    "ytd-rich-item-renderer:has(ytd-ad-slot-renderer)",
                    "ytd-rich-item-renderer:has(ytd-in-feed-ad-layout-renderer)",
                    "ytd-rich-item-renderer:has(ytd-promoted-sparkles-web-renderer)",
                    "ytd-rich-section-renderer:has(ytd-statement-banner-renderer)",
                    "ytd-rich-section-renderer:has(ytd-brand-video-singleton-renderer)",
                    "ytd-rich-section-renderer:has(ytd-ad-slot-renderer)",
                    "ytd-reel-video-renderer:has(ytd-ad-slot-renderer)",
                    "ytd-display-ad-renderer",
                    "ytd-action-companion-ad-renderer",
                ]
                .into_iter()
                .map(str::to_string),
            );
        }

        selectors.sort_unstable();
        selectors.dedup();
        selectors.truncate(MAX_COSMETIC_SELECTORS);
        let hide_selector_count = selectors.len();
        let selector_refs: Vec<&str> = selectors.iter().map(String::as_str).collect();
        let cosmetic_css = build_forgiving_cosmetic_css(&selector_refs);

        let mut procedural_actions: Vec<String> = res.procedural_actions.into_iter().collect();
        procedural_actions.sort_unstable();

        // На YouTube и Spotify работает транспортный Response Surgeon — JS-скриптлеты там не нужны
        // и палятся проверками BotGuard/DRM (`window.setTimeout` / `window.setInterval`).
        let surgeon_protected_host =
            host_matches(&host, "youtube.com") || host_matches(&host, "spotify.com");
        let injected_script = if surgeon_protected_host || res.injected_script.trim().is_empty() {
            None
        } else {
            Some(res.injected_script)
        };

        let plan = PageShieldPlan {
            host,
            cosmetic_css,
            injected_script,
            procedural_actions,
            hide_selector_count,
        };
        if plan.is_empty() {
            None
        } else {
            Some(plan)
        }
    }

    /// Генерирует неубиваемый косметический CSS (`:is(...)`) для скрытия рекламных блоков на странице.
    pub fn cosmetic_css_for_url(&self, page_url: &str) -> Option<String> {
        self.page_shield_plan(page_url)
            .and_then(|plan| plan.cosmetic_css)
    }

    pub fn is_host_whitelisted(&self, host_or_url: &str) -> bool {
        let host = extract_host_lower(host_or_url);
        if host.is_empty() {
            return false;
        }
        self.inner
            .whitelist
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|w| host_matches(&host, w))
    }

    pub fn whitelisted_hosts(&self) -> Vec<String> {
        self.inner
            .whitelist
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Включает/выключает исключение для домена и сохраняет `data/adblock_whitelist.txt`.
    /// Возвращает `true`, если домен теперь в белом списке (AdBlock отключён для этого сайта).
    pub fn toggle_whitelist_host(&self, host_or_url: &str) -> bool {
        let host = extract_host_lower(host_or_url);
        if host.is_empty() {
            return false;
        }
        let now_whitelisted = {
            let mut guard = self
                .inner
                .whitelist
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if guard.contains(&host) {
                guard.remove(&host);
                false
            } else {
                guard.insert(host);
                true
            }
        };
        self.save_whitelist();
        now_whitelisted
    }

    fn save_whitelist(&self) {
        let mut items: Vec<String> = self
            .inner
            .whitelist
            .read()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        items.sort();
        let _ = fs::create_dir_all(&self.inner.data_dir);
        let _ = fs::write(
            self.inner.data_dir.join("adblock_whitelist.txt"),
            items.join("\n"),
        );
    }

    pub fn inc_blocked_count(&self) {
        self.inner.blocked_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn rules_count(&self) -> usize {
        self.inner.rules_total.load(Ordering::Acquire)
    }

    pub fn active_blocker(&self) -> BlockerKind {
        *self
            .inner
            .active_blocker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn active_extension_path(&self) -> Option<String> {
        let blocker = self.active_blocker();
        if !matches!(blocker, BlockerKind::Ubol | BlockerKind::Adguard) {
            return None;
        }
        let guard = self
            .inner
            .extension_path
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .as_deref()
            .and_then(|raw| self.safe_ext_dir(raw))
            .map(|p| strip_unc_prefix(&p))
    }

    pub fn stats(&self) -> AdBlockStats {
        AdBlockStats {
            rules: self.rules_count(),
            blocked: self.inner.blocked_count.load(Ordering::Relaxed),
            active_blocker: self.active_blocker(),
            extension_path: self.active_extension_path(),
            whitelisted_hosts: self.inner.whitelist.read().map(|s| s.len()).unwrap_or(0),
            shield: self.inner.shield.snapshot(),
        }
    }

    pub fn is_extension_loaded(&self, path: &str) -> bool {
        self.inner
            .loaded_extensions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
    }

    pub fn mark_extension_loaded(&self, path: String) {
        self.inner
            .loaded_extensions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path);
    }

    pub fn set_builtin(&self) {
        *self
            .inner
            .active_blocker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = BlockerKind::Builtin;
        *self
            .inner
            .extension_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn set_extension_active(
        &self,
        blocker: BlockerKind,
        manifest_dir: &Path,
    ) -> Result<String, String> {
        let valid = self
            .safe_ext_dir(&manifest_dir.to_string_lossy())
            .ok_or_else(|| "Путь расширения не прошёл проверку безопасности".to_string())?;
        let clean = strip_unc_prefix(&valid);
        *self
            .inner
            .active_blocker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = blocker;
        *self
            .inner
            .extension_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(clean.clone());
        Ok(clean)
    }

    pub fn safe_ext_dir(&self, raw: &str) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains('"')
            || trimmed.contains('\n')
            || trimmed.contains('\r')
        {
            return None;
        }
        let ext_root = fs::canonicalize(self.inner.data_dir.join("extensions")).ok()?;
        let real = fs::canonicalize(Path::new(trimmed)).ok()?;
        if real.starts_with(&ext_root) && real.join("manifest.json").is_file() {
            return Some(real);
        }
        None
    }

    pub fn build_webview2_args(&self) -> String {
        self.build_webview2_args_with_extra(&[])
    }

    pub fn build_webview2_args_with_extra(&self, extra_args: &[String]) -> String {
        let mut args = vec![
            "--autoplay-policy=no-user-gesture-required".to_string(),
            "--enable-blink-features=AudioVideoTracks".to_string(),
            "--enable-features=msWebView2EnableBrowserExtensions".to_string(),
        ];

        for raw in extra_args {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.contains(['\r', '\n']) {
                args.push(trimmed.to_string());
            }
        }

        if let Some(clean_path) = self.active_extension_path() {
            self.mark_extension_loaded(clean_path.clone());
            args.push(format!("--load-extension=\"{clean_path}\""));
        }

        args.join(" ")
    }

    pub fn apply_early_webview2_args(&self) {
        self.apply_early_webview2_args_with_extra(&[]);
    }

    pub fn apply_early_webview2_args_with_extra(&self, extra_args: &[String]) {
        let joined = self.build_webview2_args_with_extra(extra_args);
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", joined);
    }

    /// Проверяет и обновляет фильтр-листы uBlock Origin + `resources.json`.
    /// - При `force == false` (фоновое автообновление) использует `ETag` / `If-Modified-Since`
    ///   (включая проверку дочерних `!#include` URL); если ничего не изменилось, не пересобирает движок.
    /// - При `force == true` (ручное обновление) скачивает свежие списки и пересобирает кэш целиком.
    pub async fn update_adblock_lists(&self, force: bool) -> Result<AdBlockUpdateOutcome, String> {
        let Some(_busy) = AtomicFlagGuard::try_acquire(&self.inner.lists_update_busy) else {
            return Err("Обновление фильтров уже выполняется".to_string());
        };

        const UBO_FILTER_URLS: &[&str] = &[
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt",
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/badware.txt",
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/privacy.txt",
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/quick-fixes.txt",
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/unbreak.txt",
            "https://easylist.to/easylist/easylist.txt",
            "https://easylist.to/easylist/easyprivacy.txt",
            "https://raw.githubusercontent.com/easylist/ruadlist/master/advblock.txt",
            "https://raw.githubusercontent.com/AdguardTeam/FiltersRegistry/master/filters/filter_1_Russian/filter.txt",
            "https://raw.githubusercontent.com/AdguardTeam/FiltersRegistry/master/filters/filter_2_Base/filter.txt",
            "https://raw.githubusercontent.com/MajkiIT/polish-ads-filter/master/polish-adblock-filters/adblock_ublock.txt",
        ];

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(CLEAN_USER_AGENT)
            .build()
            .map_err(|e| format!("Ошибка HTTP-клиента AdBlock: {e}"))?;

        let adblock_dir = self.inner.data_dir.join("adblock");
        let cache_path = adblock_dir.join("ubo_rules.txt");
        let cached_sections = fs::read_to_string(&cache_path)
            .ok()
            .map(|raw| parse_cached_sections(&raw))
            .unwrap_or_default();
        let mut http_state = load_lists_http_state(&adblock_dir);

        let mut assembled_sections: Vec<(String, String)> =
            Vec::with_capacity(UBO_FILTER_URLS.len());
        let mut updated_lists = 0usize;
        let mut unchanged_lists = 0usize;
        let mut failed_lists = 0usize;
        let mut total_includes = 0usize;

        for &url in UBO_FILTER_URLS {
            let cached_body = cached_sections.get(url);
            let prev_meta = http_state.lists.get(url).cloned();
            let can_use_conditional = !force
                && cached_body.is_some()
                && prev_meta
                    .as_ref()
                    .is_some_and(|m| m.etag.is_some() || m.last_modified.is_some());

            if can_use_conditional {
                let meta = prev_meta.as_ref().unwrap();
                match probe_conditional_list(&client, url, meta, &http_state.lists).await {
                    ConditionalListProbe::NotModified => {
                        if let Some(body) = cached_body {
                            assembled_sections.push((url.to_string(), body.clone()));
                            unchanged_lists += 1;
                            continue;
                        }
                    }
                    ConditionalListProbe::Updated {
                        root_text,
                        etag,
                        last_modified,
                    } => {
                        let mut visited = HashSet::new();
                        visited.insert(url.to_string());
                        let (expanded, inc_urls, inc_metas) =
                            expand_includes_from_root(&client, url, root_text, &mut visited).await;
                        total_includes += inc_urls.len();
                        http_state.lists.insert(
                            url.to_string(),
                            HttpCacheMeta {
                                etag,
                                last_modified,
                                include_urls: inc_urls,
                            },
                        );
                        for (inc_u, inc_m) in inc_metas {
                            http_state.lists.insert(inc_u, inc_m);
                        }
                        assembled_sections.push((url.to_string(), expanded));
                        updated_lists += 1;
                        continue;
                    }
                    ConditionalListProbe::IncludeChanged => {
                        // Корневой файл не изменился, но обновился дочерний `!#include` — перекачиваем целиком
                    }
                    ConditionalListProbe::Failed => {
                        if let Some(body) = cached_body {
                            assembled_sections.push((url.to_string(), body.clone()));
                        }
                        failed_lists += 1;
                        continue;
                    }
                }
            }

            let mut visited = HashSet::new();
            match download_list_with_includes(&client, url, &mut visited).await {
                Some(dl) => {
                    total_includes += dl.include_urls.len();
                    http_state.lists.insert(
                        url.to_string(),
                        HttpCacheMeta {
                            etag: dl.etag,
                            last_modified: dl.last_modified,
                            include_urls: dl.include_urls,
                        },
                    );
                    for (inc_u, inc_m) in dl.include_metas {
                        http_state.lists.insert(inc_u, inc_m);
                    }
                    assembled_sections.push((url.to_string(), dl.text));
                    updated_lists += 1;
                }
                None => {
                    if let Some(body) = cached_body {
                        assembled_sections.push((url.to_string(), body.clone()));
                    }
                    failed_lists += 1;
                }
            }
        }

        if updated_lists == 0 && unchanged_lists == 0 {
            return Err("Не удалось скачать ни один фильтр-лист uBlock Origin".to_string());
        }

        let (disk_resources, res_from_disk) = load_resources_from_disk(&self.inner.data_dir);
        let res_etag = if !force && res_from_disk {
            http_state.resources.etag.as_deref()
        } else {
            None
        };
        let res_lm = if !force && res_from_disk {
            http_state.resources.last_modified.as_deref()
        } else {
            None
        };

        let (resources, resources_updated) = match download_resources_json_conditional(
            &client,
            &self.inner.data_dir,
            res_etag,
            res_lm,
        )
        .await
        {
            Ok(ResourcesFetchOutcome::Updated {
                resources,
                etag,
                last_modified,
            }) => {
                http_state.resources = HttpCacheMeta {
                    etag,
                    last_modified,
                    include_urls: Vec::new(),
                };
                (resources, true)
            }
            Ok(ResourcesFetchOutcome::NotModified) => (disk_resources, false),
            Err(err) => {
                warn!("OPVS Shield: не удалось обновить resources.json ({err}), берём локальный");
                (disk_resources, false)
            }
        };

        let engine_cache_exists = adblock_dir.join("engine.dat").is_file()
            && adblock_dir.join("engine.meta.json").is_file();

        if !force && updated_lists == 0 && !resources_updated && engine_cache_exists {
            save_lists_http_state(&adblock_dir, &http_state);
            let current_rules = self.rules_count();
            info!(
                rules = current_rules,
                unchanged_lists,
                failed_lists,
                "OPVS Shield filter lists already up to date (HTTP 304)"
            );
            return Ok(AdBlockUpdateOutcome {
                rules: current_rules,
                changed: false,
                updated_lists,
                unchanged_lists,
                failed_lists,
            });
        }

        let combined = join_list_sections(&assembled_sections);
        let extra_lists: Vec<String> = assembled_sections
            .iter()
            .map(|(_, body)| body.clone())
            .collect();
        let res_count = resources.len();
        let (built, ubo_count) = build_native_engine(&extra_lists, resources);

        let mut ext_engine = ExtendedRulesEngine::from_filter_lists([BUILTIN_UBO_RULES]);
        for list in &extra_lists {
            ext_engine.add_filter_list(list);
        }
        let ext_stats = ext_engine.stats();

        {
            let _io_guard = self
                .inner
                .engine_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _ = fs::create_dir_all(&adblock_dir);
            write_file_atomic(&cache_path, combined.as_bytes());
            let (ubo_len, ubo_mtime) = file_fingerprint(&cache_path);
            save_engine_cache(&adblock_dir, &built, ubo_len, ubo_mtime, ubo_count);
            save_lists_http_state(&adblock_dir, &http_state);

            *self.inner.engine.lock().unwrap_or_else(|e| e.into_inner()) = built;
            *self
                .inner
                .extended_rules
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Arc::new(ext_engine);
            self.inner.rules_total.store(ubo_count, Ordering::Release);
            self.inner
                .rules_updated_from_net
                .store(true, Ordering::Release);
            self.mark_rules_ready();
        }

        info!(
            rules = ubo_count,
            resources = res_count,
            removeparam = ext_stats.removeparam_rules,
            replace = ext_stats.replace_rules,
            html_filter = ext_stats.html_rules,
            updated_lists,
            unchanged_lists,
            failed_lists,
            includes_expanded = total_includes,
            force,
            "OPVS Shield lists and resources updated"
        );
        Ok(AdBlockUpdateOutcome {
            rules: ubo_count,
            changed: true,
            updated_lists,
            unchanged_lists,
            failed_lists,
        })
    }

    pub async fn select_blocker(&self, blocker: BlockerKind) -> Result<Option<String>, String> {
        let Some(_busy) = AtomicFlagGuard::try_acquire(&self.inner.install_busy) else {
            return Err("Уже идёт установка блокировщика, подожди завершения...".to_string());
        };

        match blocker {
            BlockerKind::Builtin => {
                self.set_builtin();
                Ok(None)
            }
            BlockerKind::Ubol | BlockerKind::Adguard => {
                let (repo, keywords): (&str, &[&str]) = match blocker {
                    BlockerKind::Ubol => ("uBlockOrigin/uBOL-home", &["edge.zip", "chromium.zip"]),
                    BlockerKind::Adguard => (
                        "AdguardTeam/AdguardBrowserExtension",
                        &["chrome-mv3.zip", "edge-mv3.zip"],
                    ),
                    BlockerKind::Builtin => unreachable!(),
                };
                match download_curated_extension(
                    &self.inner.data_dir,
                    blocker.as_str(),
                    repo,
                    keywords,
                )
                .await
                {
                    Ok(manifest_dir) => self.set_extension_active(blocker, &manifest_dir).map(Some),
                    Err(e) => Err(e),
                }
            }
        }
    }

    pub fn update_adblock_lists_blocking(
        &self,
        force: bool,
    ) -> Result<AdBlockUpdateOutcome, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("Ошибка runtime AdBlock: {e}"))?;
        rt.block_on(self.update_adblock_lists(force))
    }

    pub fn select_blocker_blocking(&self, blocker: BlockerKind) -> Result<Option<String>, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("Ошибка runtime AdBlock: {e}"))?;
        rt.block_on(self.select_blocker(blocker))
    }
}

const MAX_FILTER_LIST_BYTES: usize = 15 * 1024 * 1024;

enum ConditionalTextFetch {
    NotModified,
    Updated {
        text: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Failed,
}

enum ConditionalListProbe {
    NotModified,
    IncludeChanged,
    Updated {
        root_text: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Failed,
}

struct DownloadedFilterList {
    text: String,
    etag: Option<String>,
    last_modified: Option<String>,
    include_urls: Vec<String>,
    include_metas: Vec<(String, HttpCacheMeta)>,
}

fn resolve_include_url(base_url: &str, directive_arg: &str) -> Option<String> {
    let rel = directive_arg.trim();
    if rel.is_empty()
        || rel.contains("://")
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.contains(['\\', '?', '#', '\0'])
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    let (dir, _) = base_url.rsplit_once('/')?;
    if !dir.starts_with("https://") {
        return None;
    }
    Some(format!("{dir}/{rel}"))
}

async fn fetch_filter_text_conditional(
    client: &reqwest::Client,
    url: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> ConditionalTextFetch {
    let mut req = client.get(url);
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    if let Some(lm) = last_modified.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
    }

    let Ok(resp) = req.send().await else {
        return ConditionalTextFetch::Failed;
    };
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return ConditionalTextFetch::NotModified;
    }
    if !resp.status().is_success() {
        return ConditionalTextFetch::Failed;
    }

    let next_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let next_last_modified = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if resp.url().scheme() != "https" {
        return ConditionalTextFetch::Failed;
    }
    let Ok(bytes) = read_bounded_bytes(resp, MAX_FILTER_LIST_BYTES).await else {
        return ConditionalTextFetch::Failed;
    };
    if bytes.is_empty() {
        return ConditionalTextFetch::Failed;
    }

    ConditionalTextFetch::Updated {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        etag: next_etag,
        last_modified: next_last_modified,
    }
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(format!(
                "Размер ответа ({cl} байт) превышает лимит {max_bytes} байт"
            ));
        }
    }
    let cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(max_bytes).min(1024 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Ошибка чтения сетевого потока: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("Ответ превышает лимит {max_bytes} байт"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn probe_conditional_list(
    client: &reqwest::Client,
    root_url: &str,
    root_meta: &HttpCacheMeta,
    all_metas: &BTreeMap<String, HttpCacheMeta>,
) -> ConditionalListProbe {
    match fetch_filter_text_conditional(
        client,
        root_url,
        root_meta.etag.as_deref(),
        root_meta.last_modified.as_deref(),
    )
    .await
    {
        ConditionalTextFetch::NotModified => {
            for inc_url in &root_meta.include_urls {
                let Some(inc_meta) = all_metas.get(inc_url) else {
                    return ConditionalListProbe::IncludeChanged;
                };
                if inc_meta.etag.is_none() && inc_meta.last_modified.is_none() {
                    return ConditionalListProbe::IncludeChanged;
                }
                match fetch_filter_text_conditional(
                    client,
                    inc_url,
                    inc_meta.etag.as_deref(),
                    inc_meta.last_modified.as_deref(),
                )
                .await
                {
                    ConditionalTextFetch::NotModified => {}
                    ConditionalTextFetch::Updated { .. } => {
                        return ConditionalListProbe::IncludeChanged;
                    }
                    ConditionalTextFetch::Failed => return ConditionalListProbe::Failed,
                }
            }
            ConditionalListProbe::NotModified
        }
        ConditionalTextFetch::Updated {
            text,
            etag,
            last_modified,
        } => ConditionalListProbe::Updated {
            root_text: text,
            etag,
            last_modified,
        },
        ConditionalTextFetch::Failed => ConditionalListProbe::Failed,
    }
}

async fn expand_includes_from_root(
    client: &reqwest::Client,
    root_url: &str,
    root_text: String,
    visited: &mut HashSet<String>,
) -> (String, Vec<String>, Vec<(String, HttpCacheMeta)>) {
    const MAX_INCLUDE_DEPTH: u8 = 3;
    const MAX_INCLUDES_PER_LIST: usize = 32;

    let mut lines: Vec<(String, String)> = root_text
        .lines()
        .map(|l| (root_url.to_string(), l.to_string()))
        .collect();
    let mut include_urls: Vec<String> = Vec::new();
    let mut include_metas: Vec<(String, HttpCacheMeta)> = Vec::new();

    for _depth in 0..MAX_INCLUDE_DEPTH {
        let mut expanded_any = false;
        let mut next_lines: Vec<(String, String)> = Vec::with_capacity(lines.len());

        for (origin_url, line) in lines {
            let trimmed = line.trim();
            if let Some(arg) = trimmed.strip_prefix("!#include") {
                if arg.starts_with(char::is_whitespace)
                    && include_urls.len() < MAX_INCLUDES_PER_LIST
                {
                    if let Some(inc_url) = resolve_include_url(&origin_url, arg) {
                        if visited.insert(inc_url.clone()) {
                            if let ConditionalTextFetch::Updated {
                                text: inc_text,
                                etag,
                                last_modified,
                            } = fetch_filter_text_conditional(client, &inc_url, None, None).await
                            {
                                include_urls.push(inc_url.clone());
                                include_metas.push((
                                    inc_url.clone(),
                                    HttpCacheMeta {
                                        etag,
                                        last_modified,
                                        include_urls: Vec::new(),
                                    },
                                ));
                                expanded_any = true;
                                for inc_line in inc_text.lines() {
                                    next_lines.push((inc_url.clone(), inc_line.to_string()));
                                }
                                continue;
                            }
                        }
                    }
                    continue;
                }
            }
            next_lines.push((origin_url, line));
        }

        lines = next_lines;
        if !expanded_any {
            break;
        }
    }

    let mut out = String::with_capacity(root_text.len() + include_urls.len() * 32_768);
    for (_, l) in lines {
        out.push_str(&l);
        out.push('\n');
    }
    (out, include_urls, include_metas)
}

async fn download_list_with_includes(
    client: &reqwest::Client,
    root_url: &str,
    visited: &mut HashSet<String>,
) -> Option<DownloadedFilterList> {
    if !visited.insert(root_url.to_string()) {
        return None;
    }
    let ConditionalTextFetch::Updated {
        text: root_text,
        etag,
        last_modified,
    } = fetch_filter_text_conditional(client, root_url, None, None).await
    else {
        return None;
    };

    let (text, include_urls, include_metas) =
        expand_includes_from_root(client, root_url, root_text, visited).await;
    Some(DownloadedFilterList {
        text,
        etag,
        last_modified,
        include_urls,
        include_metas,
    })
}

fn strip_unc_prefix(path: &Path) -> String {
    let s = path.to_string_lossy().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

pub fn parse_domain_line(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_lowercase();
    if s.is_empty()
        || s.starts_with('#')
        || s.starts_with('!')
        || s.starts_with('[')
        || s.starts_with("@@")
    {
        return None;
    }

    if let Some(rest) = s.strip_prefix("||") {
        // Принимаем только чисто доменные правила (`||example.com^`), не срезая пути вида `||ok.ru/gwtlog`
        if rest.contains('/') || rest.contains('?') {
            return None;
        }
        let host = rest.split(['^', '$']).next().unwrap_or("").trim();
        s = host.to_string();
    } else if s.starts_with("0.0.0.0 ") || s.starts_with("127.0.0.1 ") {
        s = s.split_whitespace().nth(1).unwrap_or("").to_string();
    } else if s.contains('/') || s.contains('$') || s.contains('*') {
        return None;
    }

    let s = s.trim_matches('.').trim();
    if s.len() < 4
        || s.len() > 253
        || !s.contains('.')
        || !s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'_'
        })
    {
        return None;
    }
    Some(s.to_string())
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

fn find_manifest_dir(root: &Path, depth: u8) -> Option<PathBuf> {
    if !root.is_dir() || depth > 4 {
        return None;
    }
    if root.join("manifest.json").is_file() {
        return Some(root.to_path_buf());
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_manifest_dir(&p, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

pub fn extract_zip_safe(zip_bytes: &[u8], dest_dir: &Path) -> Result<(), String> {
    let reader = Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| format!("Повреждённый ZIP-архив: {e}"))?;

    if archive.len() > MAX_EXTENSION_FILES {
        return Err(format!(
            "В ZIP-архиве расширения слишком много файлов (>{MAX_EXTENSION_FILES})"
        ));
    }

    let mut total_unpacked: u64 = 0;
    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("Ошибка чтения элемента ZIP: {e}"))?;

        if file
            .unix_mode()
            .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            return Err("Символические ссылки внутри ZIP-архива запрещены".to_string());
        }

        let Some(rel_path) = file.enclosed_name().map(|p| p.to_path_buf()) else {
            return Err("Небезопасный путь внутри ZIP-архива".to_string());
        };
        if rel_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err("Обнаружен выход за пределы папки при распаковке ZIP".to_string());
        }

        let out_path = dest_dir.join(&rel_path);
        if file.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Не удалось создать папку распаковки: {e}"))?;
        } else {
            if file.size() > MAX_EXTENSION_UNPACKED_BYTES.saturating_sub(total_unpacked) {
                return Err("Распакованный архив расширения превышает лимит 350 МБ".to_string());
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Не удалось создать родительскую папку: {e}"))?;
            }
            let mut out_f = File::create(&out_path)
                .map_err(|e| format!("Не удалось записать файл расширения: {e}"))?;
            let remaining = MAX_EXTENSION_UNPACKED_BYTES.saturating_sub(total_unpacked);
            let mut limited = (&mut file).take(remaining.saturating_add(1));
            let written = io::copy(&mut limited, &mut out_f)
                .map_err(|e| format!("Ошибка записи файла расширения: {e}"))?;
            if written > remaining {
                drop(out_f);
                let _ = fs::remove_file(&out_path);
                return Err("Распакованный архив расширения превышает лимит 350 МБ".to_string());
            }
            total_unpacked = total_unpacked.saturating_add(written);
        }
    }
    Ok(())
}

async fn download_curated_extension(
    data_dir: &Path,
    blocker_id: &str,
    repo: &str,
    keywords: &[&str],
) -> Result<PathBuf, String> {
    let ext_root = data_dir.join("extensions");
    fs::create_dir_all(&ext_root)
        .map_err(|e| format!("Не удалось создать папку extensions: {e}"))?;

    let target_root = ext_root.join(blocker_id);
    if let Some(existing) = find_manifest_dir(&target_root, 0) {
        return Ok(existing);
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(35))
        .user_agent(CLEAN_USER_AGENT)
        .build()
        .map_err(|e| format!("Ошибка HTTP-клиента: {e}"))?;

    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let api_resp = client
        .get(&api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Ошибка запроса к GitHub: {e}"))?
        .error_for_status()
        .map_err(|e| format!("GitHub API вернул ошибку: {e}"))?;
    if api_resp.url().scheme() != "https" {
        return Err("Небезопасный редирект GitHub API отклонён".to_string());
    }
    let api_bytes = read_bounded_bytes(api_resp, MAX_GITHUB_API_BYTES).await?;
    let rel: Value = serde_json::from_slice(&api_bytes)
        .map_err(|e| format!("Некорректный JSON от GitHub: {e}"))?;

    let assets = rel
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("В релизе {repo} не найдены файлы"))?;

    let mut chosen_url: Option<String> = None;
    'outer: for kw in keywords {
        for asset in assets {
            let name = asset
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            if name.contains(kw) {
                if let Some(dl) = asset.get("browser_download_url").and_then(|v| v.as_str()) {
                    chosen_url = Some(dl.to_string());
                    break 'outer;
                }
            }
        }
    }

    let Some(dl_url) = chosen_url else {
        return Err(format!("Не найден архив MV3 в релизе {repo}"));
    };

    let parsed_dl =
        url::Url::parse(&dl_url).map_err(|_| "Некорректный URL архива расширения".to_string())?;
    if parsed_dl.scheme() != "https" {
        return Err("Загрузка расширений разрешена только по HTTPS".to_string());
    }

    let zip_resp = client
        .get(&dl_url)
        .send()
        .await
        .map_err(|e| format!("Ошибка загрузки архива с GitHub: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Ошибка HTTP при скачивании расширения: {e}"))?;
    if zip_resp.url().scheme() != "https" {
        return Err("Небезопасный редирект на HTTP при загрузке расширения отклонён".to_string());
    }
    let zip_bytes = read_bounded_bytes(zip_resp, MAX_EXTENSION_ZIP_BYTES).await?;

    let tmp_dir = ext_root.join(format!(".tmp_{blocker_id}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("Не удалось создать временную папку: {e}"))?;

    if let Err(e) = extract_zip_safe(&zip_bytes, &tmp_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(e);
    }

    if find_manifest_dir(&tmp_dir, 0).is_none() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err("В архиве не найден manifest.json".to_string());
    }

    let _ = fs::remove_dir_all(&target_root);
    if fs::rename(&tmp_dir, &target_root).is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err("Не удалось перенести распакованное расширение".to_string());
    }

    find_manifest_dir(&target_root, 0).ok_or_else(|| "В архиве не найден manifest.json".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shield_replaces_spotify_ads_with_noop_and_preserves_state_and_audio_streams() {
        let dir = std::env::temp_dir().join("opvs_adblock_unit_test");
        let engine = AdBlockEngine::new(dir, BlockerKind::Builtin, None);

        // Внутренние spclient API не рвём, чтобы не ронять Web Player SDK
        assert_eq!(
            engine.evaluate_request(
                "https://spclient.wg.spotify.com/ads/v2/config",
                "https://open.spotify.com/",
                "xmlhttprequest",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://adeventtracker.spotify.com/v1/event",
                "https://open.spotify.com/",
                "fetch",
                "POST"
            ),
            BlockDecision::ReplaceNoop(NoopKind::Json)
        );
        // CORS preflight никогда не блокируется
        assert_eq!(
            engine.evaluate_request(
                "https://adeventtracker.spotify.com/v1/event",
                "https://open.spotify.com/",
                "fetch",
                "OPTIONS"
            ),
            BlockDecision::Allow
        );
        // Стейт-машина и DRM проходят к серверу (стейт-машину патчит Response Surgeon)
        assert_eq!(
            engine.evaluate_request(
                "https://spclient.wg.spotify.com/track-playback/v1/devices/abc/state",
                "https://open.spotify.com/",
                "fetch",
                "PUT"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://spclient.wg.spotify.com/widevine-license/v1/audio/license",
                "https://open.spotify.com/",
                "xmlhttprequest",
                "POST"
            ),
            BlockDecision::Allow
        );
        // Аудио/видеореклама Spotify (`$media`) подменяется валидным `noop-1s.mp4`
        assert_eq!(
            engine.evaluate_request(
                "https://adstudio-assets.scdn.co/audio/max_burgers.mp3",
                "https://open.spotify.com/",
                "media",
                "GET"
            ),
            BlockDecision::ReplaceNoop(NoopKind::MediaMp4)
        );
        assert_eq!(
            engine.evaluate_request(
                "https://audio-fa.scdn.co/mp3/ad_spot.mp3",
                "https://open.spotify.com/",
                "media",
                "GET"
            ),
            BlockDecision::ReplaceNoop(NoopKind::MediaMp4)
        );
        assert_eq!(
            engine.evaluate_request(
                "https://heads-fa.spotifycdn.com/audio/ad_slot",
                "https://open.spotify.com/",
                "media",
                "GET"
            ),
            BlockDecision::ReplaceNoop(NoopKind::MediaMp4)
        );
        assert_eq!(
            engine.evaluate_request(
                "https://audio-ak-spotify-com.akamaized.net/audio/12345",
                "https://open.spotify.com/",
                "media",
                "GET"
            ),
            BlockDecision::ReplaceNoop(NoopKind::MediaMp4)
        );
        // Реальная музыка Spotify (Widevine DRM через `fetch`/`xhr`) никогда не трогается
        assert_eq!(
            engine.evaluate_request(
                "https://audio-ak-spotify-com.akamaized.net/audio/12345",
                "https://open.spotify.com/",
                "fetch",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://heads-fa.spotifycdn.com/audio/real_track",
                "https://open.spotify.com/",
                "fetch",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://audio4-fa.scdn.co/audio/real_track_12345",
                "https://open.spotify.com/",
                "fetch",
                "GET"
            ),
            BlockDecision::Allow
        );
        // BotGuard / PO Token YouTube никогда не блокируется
        assert_eq!(
            engine.evaluate_request(
                "https://jnn-pa.googleapis.com/$rpc/google.internal.waa.v1.Waa/GenerateIT",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "xmlhttprequest",
                "POST"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://www.google.com/js/th/botguard_challenge.js",
                "https://www.youtube.com/",
                "script",
                "GET"
            ),
            BlockDecision::Allow
        );
        // Видео-эмбеды (OK, Mail.ru, VK) и аватарки YouTube не режутся соцтрекерами
        assert_eq!(
            engine.evaluate_request(
                "https://ok.ru/videoembed/17203930008195",
                "https://animejoya.ru/tv-serialy/test.html",
                "document",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://my.mail.ru/video/embed/8160712083176948399",
                "https://animejoya.ru/tv-serialy/test.html",
                "document",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://my.mail.ru/+/video/meta/8160712083176948399",
                "https://my.mail.ru/video/embed/8160712083176948399",
                "xmlhttprequest",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://yt3.googleusercontent.com/avatar123",
                "https://www.youtube.com/",
                "image",
                "GET"
            ),
            BlockDecision::Allow
        );
        // HLS-манифест проходит в Response Surgeon
        assert_eq!(
            engine.evaluate_request(
                "https://cdn.example.tv/live/index.m3u8",
                "https://example.tv/",
                "xmlhttprequest",
                "GET"
            ),
            BlockDecision::Allow
        );

        let css = engine
            .cosmetic_css_for_url("https://open.spotify.com/")
            .unwrap_or_default();
        assert!(css.contains(":is("));
        assert!(css.contains("ad-slot-container"));

        let yt_plan = engine
            .page_shield_plan("https://www.youtube.com/")
            .expect("должен собрать план защиты для YouTube");
        assert!(yt_plan
            .cosmetic_css
            .as_deref()
            .unwrap_or("")
            .contains("ytd-rich-item-renderer:has(ytd-ad-slot-renderer)"));
        assert!(
            yt_plan.injected_script.is_none(),
            "на YouTube не инжектим JS-скриптлеты поверх Response Surgeon"
        );
    }

    #[test]
    fn shield_does_not_break_dzen_mail_ok_or_twitch_ui_with_substring_or_legacy_domains() {
        let dir = std::env::temp_dir().join("opvs_adblock_fp_regression_test");
        let engine = AdBlockEngine::new(dir, BlockerKind::Builtin, None);

        // Дзен, Mail.ru и OK.ru ресурсы видеоплеера не должны резаться без точного правила
        assert_eq!(
            engine.evaluate_request(
                "https://static.dzeninfra.ru/s3/zen-apps/video-embed/1.6.1/video-embed.modern.bundle.js",
                "https://dzen.ru/embed/oVEb-MpAOAAA",
                "script",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://cdn68.my.mail.ru/hv/82992792.mp4",
                "https://my.mail.ru/video/embed/8160712083176948399",
                "media",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://my4.imgsmail.ru/mail/ru/images/js/myjs/mm/out/min/video-html5/wrapper/preroll-element_re.js",
                "https://my.mail.ru/video/embed/8160712083176948399",
                "script",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://ok.ru/web-api/pts/music.app/ru",
                "https://ok.ru/videoembed/17203930008195",
                "script",
                "GET"
            ),
            BlockDecision::Allow
        );
        // Баннеры UI и превью стримов Twitch не должны попадать под грубый поиск подстрок
        assert_eq!(
            engine.evaluate_request(
                "https://assets.twitch.tv/assets/features.dmca-strike-banner-78fb4ea7.js",
                "https://www.twitch.tv/",
                "script",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.evaluate_request(
                "https://static-cdn.jtvnw.net/previews-ttv/live_user_betboom_sb_cs-640x360.jpg",
                "https://www.twitch.tv/",
                "image",
                "GET"
            ),
            BlockDecision::Allow
        );
        // Настоящий рекламный VAST/preroll-путь и зеркала Метрики режутся
        assert_eq!(
            engine.evaluate_request(
                "https://ads.example.test/preroll/slot.mp4",
                "https://cinema.test/",
                "media",
                "GET"
            ),
            BlockDecision::ReplaceNoop(NoopKind::MediaMp4)
        );
        for host in [
            "mc.yandex.ru",
            "mc.yandex.md",
            "mc.yandex.by",
            "mc.yandex.kz",
            "mc.yandex.ua",
        ] {
            assert_eq!(
                engine.evaluate_request(
                    &format!("https://{host}/metrika/tag.js"),
                    "https://cinema.test/",
                    "script",
                    "GET"
                ),
                BlockDecision::ReplaceNoop(NoopKind::Script)
            );
        }
        assert!(parse_domain_line("||ok.ru/gwtlog").is_none());
        assert_eq!(
            parse_domain_line("||doubleclick.net^").as_deref(),
            Some("doubleclick.net")
        );
    }

    #[test]
    fn engine_supports_redirect_resources_and_binary_cache_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("opvs_adblock_cache_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let adblock_dir = dir.join("adblock");
        let _ = fs::create_dir_all(&adblock_dir);

        let extra = vec![
            "||ads.redirect-test.example/tag.js$script,redirect=noopjs\n\
                     ||buzz.redirect-test.example^$subdocument\n\
                     redirect-test.example##div:has-text(Sponsored)\n\
                     redirect-test.example#?#div.promo:contains(Casino)\n\
                     redirect-test.example#$#.overlay { remove: true; }\n\
                     redirect-test.example#%#//scriptlet('prevent-fetch', '/vast/')\n\
                     redirect-test.example##+js(set, __opvs_test_flag, false)"
                .to_string(),
        ];
        let (built, cnt) = build_native_engine(&extra, load_resources_from_disk(&dir).0);
        save_engine_cache(&adblock_dir, &built, 123, 456, cnt);

        let (loaded, loaded_cnt) =
            try_load_engine_cache(&adblock_dir, 123, 456, load_resources_from_disk(&dir).0)
                .expect("должен десериализовать бинарный кэш engine.dat");
        assert_eq!(loaded_cnt, cnt);

        let req = Request::new(
            "https://ads.redirect-test.example/tag.js",
            "https://redirect-test.example/",
            "script",
            "GET",
        )
        .unwrap();
        let res = loaded.check_network_request(&req);
        assert!(res
            .redirect
            .as_deref()
            .is_some_and(|u| u.starts_with("data:")));

        let sub_req = Request::new(
            "https://buzz.redirect-test.example/frame",
            "https://redirect-test.example/",
            "subdocument",
            "GET",
        )
        .unwrap();
        assert!(loaded.check_network_request(&sub_req).filter.is_some());

        let cos = loaded.url_cosmetic_resources("https://redirect-test.example/");
        assert!(
            cos.procedural_actions.len() >= 3,
            "uBO и оттранслированные AdGuard procedural-правила должны сохраняться в кэше"
        );
        assert!(
            cos.injected_script.contains("__opvs_test_flag"),
            "встроенный скриптлет set должен разворачиваться в injected_script"
        );
        assert!(
            cos.injected_script.contains("/vast/"),
            "оттранслированный AdGuard scriptlet prevent-fetch должен разворачиваться в injected_script"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_sections_roundtrip_and_lists_http_state_persistence() {
        let sections = vec![
            (
                "https://example.com/list1.txt".to_string(),
                "||ads.one.test^\n||track.one.test^\n".to_string(),
            ),
            (
                "https://example.com/list2.txt".to_string(),
                "||ads.two.test^".to_string(),
            ),
        ];
        let joined = join_list_sections(&sections);
        let parsed = parse_cached_sections(&joined);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed
                .get("https://example.com/list1.txt")
                .map(String::as_str),
            Some("||ads.one.test^\n||track.one.test^\n")
        );
        assert_eq!(
            parsed
                .get("https://example.com/list2.txt")
                .map(String::as_str),
            Some("||ads.two.test^\n")
        );
        // Старый файл без секционных маркеров возвращает пустую карту (безопасный ребилд)
        assert!(parse_cached_sections("||legacy.rule^\n").is_empty());

        let dir =
            std::env::temp_dir().join(format!("opvs_adblock_http_state_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ListsHttpState::default();
        st.lists.insert(
            "https://example.com/list1.txt".to_string(),
            HttpCacheMeta {
                etag: Some("\"abc123\"".to_string()),
                last_modified: Some("Thu, 24 Dec 2026 08:00:00 GMT".to_string()),
                include_urls: vec!["https://example.com/inc.txt".to_string()],
            },
        );
        st.resources.etag = Some("\"res-v1\"".to_string());
        save_lists_http_state(&dir, &st);
        let loaded = load_lists_http_state(&dir);
        assert_eq!(loaded, st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_blocker_mode_steps_aside_for_builtin_filter() {
        let dir = std::env::temp_dir().join("opvs_adblock_ext_mode_test");
        let engine = AdBlockEngine::new(dir, BlockerKind::Adguard, None);
        assert_eq!(
            engine.evaluate_request(
                "https://doubleclick.net/tag.js",
                "https://example.com/",
                "script",
                "GET"
            ),
            BlockDecision::Allow
        );
        assert!(engine
            .cosmetic_css_for_url("https://open.spotify.com/")
            .is_none());
    }

    #[test]
    fn resolve_include_url_allows_relative_and_rejects_escape() {
        let base =
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt";
        assert_eq!(
            resolve_include_url(base, "filters-2026.txt").as_deref(),
            Some("https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters-2026.txt")
        );
        assert_eq!(
            resolve_include_url(base, "sub/list.txt").as_deref(),
            Some("https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/sub/list.txt")
        );
        assert!(resolve_include_url(base, "../secret.txt").is_none());
        assert!(resolve_include_url(base, "https://evil.com/a.txt").is_none());
        assert!(resolve_include_url(base, "/abs.txt").is_none());
        assert!(resolve_include_url("http://insecure.example/f.txt", "a.txt").is_none());
    }

    #[test]
    fn engine_extracts_csp_directives_and_formats_extra_webview2_args() {
        let dir =
            std::env::temp_dir().join(format!("opvs_adblock_csp_test_{}", std::process::id()));
        let extra = vec!["||csp-test.example^$csp=script-src 'self'".to_string()];
        let (built, _) = build_native_engine(&extra, load_resources_from_disk(&dir).0);
        let req = Request::new(
            "https://csp-test.example/embed",
            "https://parent.example/",
            "subdocument",
            "GET",
        )
        .unwrap();
        let csp = built
            .get_csp_directives(&req)
            .expect("должен вернуть $csp директиву");
        assert!(csp.contains("script-src 'self'"));

        let engine = AdBlockEngine::new(dir, BlockerKind::Builtin, None);
        let joined = engine.build_webview2_args_with_extra(&[
            "--proxy-server=http://127.0.0.1:54321".to_string(),
            "--ignore-certificate-errors-spki-list=AAA,BBB".to_string(),
            "bad\nline".to_string(),
        ]);
        assert!(joined.contains("--proxy-server=http://127.0.0.1:54321"));
        assert!(joined.contains("--ignore-certificate-errors-spki-list=AAA,BBB"));
        assert!(!joined.contains("bad\nline"));
    }
}
