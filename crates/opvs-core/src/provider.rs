use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::AbortHandle;
use tracing::warn;

pub type ProviderFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Метаданные источника контента для пилюли Омнибокса, роутинга префиксов и плагинов.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
    /// Уникальный идентификатор провайдера (`"local"`, `"web"`, id Lua-плагина).
    pub id: String,
    /// Название для пилюли Омнибокса (RU).
    pub name_ru: String,
    /// Название для пилюли Омнибокса (EN).
    pub name_en: String,
    /// Ключ иконки из набора Phosphor (`"folder"`, `"play"`, `"globe"`, `"music"`, `"download"`, `"search"`).
    pub icon_id: String,
    /// Короткий префикс для быстрого поиска из режима «Все», например `"dl:"` или `"loc:"`.
    pub prefix: String,
    /// Подсказка в поле Омнибокса при активной пилюле (RU).
    pub placeholder_ru: String,
    /// Подсказка в поле Омнибокса при активной пилюле (EN).
    pub placeholder_en: String,
    pub supports_search: bool,
    pub supports_home_feed: bool,
    /// Локальный источник (отвечает мгновенно, без сети).
    pub is_local: bool,
    /// Если `true` — провайдер не опрашивается в общем режиме «Все», только при выборе пилюли или по префиксу.
    #[serde(default)]
    pub explicit_only: bool,
    /// Порядок в пилюле Омнибокса и приоритет при равном скоре (меньше = выше).
    pub priority: u16,
}

impl ProviderInfo {
    pub fn localized_name(&self, lang: &str) -> &str {
        if lang.eq_ignore_ascii_case("en") {
            &self.name_en
        } else {
            &self.name_ru
        }
    }

    pub fn localized_placeholder(&self, lang: &str) -> &str {
        if lang.eq_ignore_ascii_case("en") {
            &self.placeholder_en
        } else {
            &self.placeholder_ru
        }
    }

    /// Нормализованный префикс в нижнем регистре с завершающим `:` (или `None`, если не задан).
    pub fn normalized_prefix(&self) -> Option<String> {
        let trimmed = self.prefix.trim().trim_end_matches(':');
        if trimmed.is_empty() {
            None
        } else {
            Some(format!("{}:", trimmed.to_ascii_lowercase()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Audio,
    Stream,
    Channel,
    Playlist,
    WebApp,
    WebPage,
}

/// Действие при клике / Enter по результату поиска.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MediaAction {
    /// Открыть нативно в `libmpv` (локальный путь или прямой медиапоток).
    PlayNative { uri: String },
    /// Открыть во встроенном `mod-web` (кино/аниме-сайт, Spotify Web и др.).
    OpenWeb { url: String },
    /// Открыть вложенную ленту провайдера (канал, плейлист, папка).
    OpenFeed {
        provider_id: String,
        feed_id: String,
    },
    /// Выполнить фоновую команду Luau-плагина (скачивание, настройка, синхронизация трекера).
    PluginCommand {
        plugin_id: String,
        command: String,
        arg: String,
    },
}

/// Единая карточка результата от любого встроенного или внешнего `MediaProvider`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaItem {
    pub id: String,
    pub provider_id: String,
    pub title: String,
    pub subtitle: String,
    pub duration_sec: Option<f64>,
    pub badge: String,
    pub thumbnail_url: Option<String>,
    pub kind: MediaKind,
    pub action: MediaAction,
    /// Релевантность внутри провайдера (`0..=100_000`, больше = выше).
    pub score: u32,
}

/// Кооперативный токен отмены (работает и в `async`, и в синхронных потоках `nucleo`/`walkdir`).
#[derive(Debug, Clone, Default)]
pub struct SearchCancel(Arc<AtomicBool>);

impl SearchCancel {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub limit: usize,
    pub cancel: SearchCancel,
}

/// Инкрементальное событие поиска, приходящее в UI по мере ответов провайдеров.
#[derive(Debug, Clone)]
pub enum SearchEvent {
    ProviderResult {
        request_id: u64,
        provider_id: String,
        items: Vec<MediaItem>,
        elapsed_ms: u64,
    },
    ProviderError {
        request_id: u64,
        provider_id: String,
        error: String,
    },
    Completed {
        request_id: u64,
    },
}

/// Единый контракт провайдера контента (локальная библиотека, Web-сайты, Lua-плагины).
pub trait MediaProvider: Send + Sync {
    fn info(&self) -> ProviderInfo;

    /// Позволяет встроенному модулю автоматически скрываться из Омнибокса при отключении.
    fn is_enabled(&self) -> bool {
        true
    }

    fn search<'a>(&'a self, req: SearchRequest) -> ProviderFuture<'a, Vec<MediaItem>>;

    fn home_feed<'a>(
        &'a self,
        _limit: usize,
        _cancel: SearchCancel,
    ) -> ProviderFuture<'a, Vec<MediaItem>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    pub provider_override: Option<String>,
    pub clean_query: String,
}

struct RegisteredProvider {
    info: ProviderInfo,
    enabled: bool,
    provider: Arc<dyn MediaProvider>,
}

struct ActiveSearch {
    request_id: u64,
    cancel: SearchCancel,
    aborts: Vec<AbortHandle>,
}

impl ActiveSearch {
    fn abort(&self) {
        self.cancel.cancel();
        for handle in &self.aborts {
            handle.abort();
        }
    }
}

struct FinishGuard {
    request_id: u64,
    remaining: Arc<AtomicUsize>,
    cancel: SearchCancel,
    tx: mpsc::Sender<SearchEvent>,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 && !self.cancel.is_cancelled() {
            let _ = self.tx.send(SearchEvent::Completed {
                request_id: self.request_id,
            });
        }
    }
}

struct RegistryInner {
    providers: RwLock<Vec<RegisteredProvider>>,
    next_request_id: AtomicU64,
    active_search: Mutex<Option<ActiveSearch>>,
    bg_runtime: Mutex<Option<Runtime>>,
}

/// Потокобезопасный реестр провайдеров и диспетчер инкрементального поиска для Омнибокса.
#[derive(Clone)]
pub struct MediaProviderRegistry {
    inner: Arc<RegistryInner>,
}

impl Default for MediaProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaProviderRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                providers: RwLock::new(Vec::new()),
                next_request_id: AtomicU64::new(0),
                active_search: Mutex::new(None),
                bg_runtime: Mutex::new(None),
            }),
        }
    }

    fn bg_handle(&self) -> Option<Handle> {
        let mut guard = self
            .inner
            .bg_runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            match Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("opvs-provider")
                .enable_all()
                .build()
            {
                Ok(rt) => *guard = Some(rt),
                Err(err) => {
                    warn!("Не удалось запустить Tokio runtime для провайдеров: {err}");
                    return None;
                }
            }
        }
        guard.as_ref().map(|rt| rt.handle().clone())
    }

    /// Запускает поиск на встроенном фоновом рантайме (удобно из UI-потока Slint).
    pub fn start_search_bg(
        &self,
        raw_query: &str,
        selected_provider_id: Option<&str>,
        limit_per_provider: usize,
        timeout: Duration,
        tx: mpsc::Sender<SearchEvent>,
    ) -> u64 {
        if let Some(handle) = self.bg_handle() {
            self.start_search(
                &handle,
                raw_query,
                selected_provider_id,
                limit_per_provider,
                timeout,
                tx,
            )
        } else {
            let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(SearchEvent::Completed { request_id });
            request_id
        }
    }

    /// Загружает домашнюю ленту провайдера на встроенном фоновом рантайме.
    pub fn start_home_feed_bg(
        &self,
        selected_provider_id: Option<&str>,
        limit_per_provider: usize,
        timeout: Duration,
        tx: mpsc::Sender<SearchEvent>,
    ) -> u64 {
        if let Some(handle) = self.bg_handle() {
            self.start_home_feed(
                &handle,
                selected_provider_id,
                limit_per_provider,
                timeout,
                tx,
            )
        } else {
            let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(SearchEvent::Completed { request_id });
            request_id
        }
    }

    /// Отменяет активный поиск и мягко останавливает фоновый рантайм при выходе из приложения.
    pub fn shutdown(&self) {
        self.cancel_active();
        let rt = self
            .inner
            .bg_runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(rt) = rt {
            rt.shutdown_timeout(Duration::from_millis(200));
        }
    }

    /// Регистрирует провайдер или заменяет существующий с тем же `id` (удобно для hot-reload).
    pub fn register(&self, provider: Arc<dyn MediaProvider>) {
        let info = provider.info();
        let mut list = self
            .inner
            .providers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = list.iter_mut().find(|p| p.info.id == info.id) {
            existing.info = info;
            existing.provider = provider;
        } else {
            list.push(RegisteredProvider {
                info,
                enabled: true,
                provider,
            });
        }
        list.sort_by(|a, b| {
            a.info
                .priority
                .cmp(&b.info.priority)
                .then_with(|| a.info.id.cmp(&b.info.id))
        });
    }

    pub fn unregister(&self, provider_id: &str) -> bool {
        let mut list = self
            .inner
            .providers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|p| p.info.id != provider_id);
        list.len() != before
    }

    pub fn set_enabled(&self, provider_id: &str, enabled: bool) -> bool {
        let mut list = self
            .inner
            .providers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = list.iter_mut().find(|p| p.info.id == provider_id) {
            entry.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Возвращает список активных провайдеров в порядке отображения в пилюле Омнибокса.
    pub fn active_providers(&self) -> Vec<ProviderInfo> {
        let list = self
            .inner
            .providers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        list.iter()
            .filter(|p| p.enabled && p.provider.is_enabled())
            .map(|p| p.info.clone())
            .collect()
    }

    pub fn all_providers(&self) -> Vec<(ProviderInfo, bool)> {
        let list = self
            .inner
            .providers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        list.iter()
            .map(|p| (p.info.clone(), p.enabled && p.provider.is_enabled()))
            .collect()
    }

    pub fn provider_priority(&self, provider_id: &str) -> u16 {
        let list = self
            .inner
            .providers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        list.iter()
            .find(|p| p.info.id == provider_id)
            .map(|p| p.info.priority)
            .unwrap_or(u16::MAX)
    }

    /// Разбирает префикс вида `dl: https://...` / `loc: sample`, не трогая URL и пути Windows (`C:\...`).
    pub fn parse_query(&self, raw: &str) -> ParsedQuery {
        let trimmed = raw.trim();
        if trimmed.is_empty() || looks_like_url_or_windows_path(trimmed) {
            return ParsedQuery {
                provider_override: None,
                clean_query: trimmed.to_string(),
            };
        }

        let lower = trimmed.to_ascii_lowercase();
        let list = self
            .inner
            .providers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for entry in list.iter().filter(|p| p.enabled && p.provider.is_enabled()) {
            if let Some(prefix) = entry.info.normalized_prefix() {
                if lower.starts_with(&prefix) {
                    let rest = trimmed[prefix.len()..].trim();
                    return ParsedQuery {
                        provider_override: Some(entry.info.id.clone()),
                        clean_query: rest.to_string(),
                    };
                }
            }
        }

        ParsedQuery {
            provider_override: None,
            clean_query: trimmed.to_string(),
        }
    }

    /// Принудительно отменяет текущий активный поиск (например, при очистке Омнибокса).
    pub fn cancel_active(&self) -> Option<u64> {
        let mut guard = self
            .inner
            .active_search
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take().map(|active| {
            let id = active.request_id;
            active.abort();
            id
        })
    }

    fn install_active_search(&self, active: ActiveSearch) {
        let mut guard = self
            .inner
            .active_search
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|prev| prev.request_id > active.request_id)
        {
            active.abort();
            return;
        }
        if let Some(prev) = guard.replace(active) {
            prev.abort();
        }
    }

    /// Запускает инкрементальный поиск по выбранному провайдеру или по всем активным (`None`).
    /// Провайдеры с `explicit_only = true` вызываются только при явном выборе пилюли или по префиксу.
    pub fn start_search(
        &self,
        rt: &Handle,
        raw_query: &str,
        selected_provider_id: Option<&str>,
        limit_per_provider: usize,
        timeout: Duration,
        tx: mpsc::Sender<SearchEvent>,
    ) -> u64 {
        self.cancel_active();

        let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        let parsed = self.parse_query(raw_query);
        if parsed.clean_query.is_empty() {
            let _ = tx.send(SearchEvent::Completed { request_id });
            return request_id;
        }

        let target_id = parsed.provider_override.as_deref().or(selected_provider_id);

        let targets: Vec<(ProviderInfo, Arc<dyn MediaProvider>)> = {
            let list = self
                .inner
                .providers
                .read()
                .unwrap_or_else(|e| e.into_inner());
            list.iter()
                .filter(|p| p.enabled && p.provider.is_enabled() && p.info.supports_search)
                .filter(|p| match target_id {
                    Some(id) => p.info.id == id,
                    None => !p.info.explicit_only,
                })
                .map(|p| (p.info.clone(), Arc::clone(&p.provider)))
                .collect()
        };

        if targets.is_empty() {
            let _ = tx.send(SearchEvent::Completed { request_id });
            return request_id;
        }

        let cancel = SearchCancel::new();
        let remaining = Arc::new(AtomicUsize::new(targets.len()));
        let mut aborts = Vec::with_capacity(targets.len());

        for (info, provider) in targets {
            let req = SearchRequest {
                query: parsed.clean_query.clone(),
                limit: limit_per_provider.max(1),
                cancel: cancel.clone(),
            };
            let tx_clone = tx.clone();
            let cancel_clone = cancel.clone();
            let remaining_clone = Arc::clone(&remaining);

            let join = rt.spawn(async move {
                let _guard = FinishGuard {
                    request_id,
                    remaining: remaining_clone,
                    cancel: cancel_clone.clone(),
                    tx: tx_clone.clone(),
                };
                let started = Instant::now();
                let outcome = tokio::time::timeout(timeout, provider.search(req)).await;

                if cancel_clone.is_cancelled() {
                    return;
                }

                match outcome {
                    Ok(Ok(mut items)) => {
                        for item in &mut items {
                            if item.provider_id.is_empty() {
                                item.provider_id = info.id.clone();
                            }
                        }
                        let _ = tx_clone.send(SearchEvent::ProviderResult {
                            request_id,
                            provider_id: info.id,
                            items,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                    }
                    Ok(Err(err)) => {
                        warn!(provider = %info.id, "Ошибка поиска MediaProvider: {err}");
                        let _ = tx_clone.send(SearchEvent::ProviderError {
                            request_id,
                            provider_id: info.id,
                            error: err.to_string(),
                        });
                    }
                    Err(_) => {
                        warn!(provider = %info.id, timeout_ms = timeout.as_millis() as u64, "Таймаут MediaProvider");
                        let _ = tx_clone.send(SearchEvent::ProviderError {
                            request_id,
                            provider_id: info.id,
                            error: format!("timeout ({} ms)", timeout.as_millis()),
                        });
                    }
                }
            });

            aborts.push(join.abort_handle());
        }

        self.install_active_search(ActiveSearch {
            request_id,
            cancel,
            aborts,
        });

        request_id
    }

    /// Загружает домашнюю ленту конкретного провайдера (или всех не-изолированных, кто поддерживает `home_feed`).
    pub fn start_home_feed(
        &self,
        rt: &Handle,
        selected_provider_id: Option<&str>,
        limit_per_provider: usize,
        timeout: Duration,
        tx: mpsc::Sender<SearchEvent>,
    ) -> u64 {
        self.cancel_active();

        let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        let targets: Vec<(ProviderInfo, Arc<dyn MediaProvider>)> = {
            let list = self
                .inner
                .providers
                .read()
                .unwrap_or_else(|e| e.into_inner());
            list.iter()
                .filter(|p| p.enabled && p.provider.is_enabled() && p.info.supports_home_feed)
                .filter(|p| match selected_provider_id {
                    Some(id) => p.info.id == id,
                    None => !p.info.explicit_only,
                })
                .map(|p| (p.info.clone(), Arc::clone(&p.provider)))
                .collect()
        };

        if targets.is_empty() {
            let _ = tx.send(SearchEvent::Completed { request_id });
            return request_id;
        }

        let cancel = SearchCancel::new();
        let remaining = Arc::new(AtomicUsize::new(targets.len()));
        let mut aborts = Vec::with_capacity(targets.len());

        for (info, provider) in targets {
            let tx_clone = tx.clone();
            let cancel_clone = cancel.clone();
            let remaining_clone = Arc::clone(&remaining);
            let limit = limit_per_provider.max(1);

            let join = rt.spawn(async move {
                let _guard = FinishGuard {
                    request_id,
                    remaining: remaining_clone,
                    cancel: cancel_clone.clone(),
                    tx: tx_clone.clone(),
                };
                let started = Instant::now();
                let outcome =
                    tokio::time::timeout(timeout, provider.home_feed(limit, cancel_clone.clone()))
                        .await;

                if cancel_clone.is_cancelled() {
                    return;
                }

                match outcome {
                    Ok(Ok(mut items)) => {
                        for item in &mut items {
                            if item.provider_id.is_empty() {
                                item.provider_id = info.id.clone();
                            }
                        }
                        let _ = tx_clone.send(SearchEvent::ProviderResult {
                            request_id,
                            provider_id: info.id,
                            items,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                    }
                    Ok(Err(err)) => {
                        let _ = tx_clone.send(SearchEvent::ProviderError {
                            request_id,
                            provider_id: info.id,
                            error: err.to_string(),
                        });
                    }
                    Err(_) => {
                        let _ = tx_clone.send(SearchEvent::ProviderError {
                            request_id,
                            provider_id: info.id,
                            error: format!("timeout ({} ms)", timeout.as_millis()),
                        });
                    }
                }
            });

            aborts.push(join.abort_handle());
        }

        self.install_active_search(ActiveSearch {
            request_id,
            cancel,
            aborts,
        });

        request_id
    }
}

/// Объединяет результаты от разных провайдеров: дедупликация по `(provider_id, id)`
/// и сортировка по `(score desc, provider_priority asc, title asc)`.
pub fn merge_search_results<F>(
    batches: impl IntoIterator<Item = MediaItem>,
    priority_of: F,
    max_total: usize,
) -> Vec<MediaItem>
where
    F: Fn(&str) -> u16,
{
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in batches {
        let key = (item.provider_id.clone(), item.id.clone());
        if seen.insert(key) {
            out.push(item);
        }
    }
    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| priority_of(&a.provider_id).cmp(&priority_of(&b.provider_id)))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    if max_total > 0 && out.len() > max_total {
        out.truncate(max_total);
    }
    out
}

fn looks_like_url_or_windows_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    let low = s.to_ascii_lowercase();
    low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("file://")
        || low.starts_with("magnet:")
        || low.starts_with("rtsp://")
        || low.starts_with("rtmp://")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct FakeProvider {
        info: ProviderInfo,
        enabled_flag: Arc<AtomicBool>,
        delay: Duration,
        items: Vec<MediaItem>,
        fail_msg: Option<String>,
        observed_cancel: Option<Arc<AtomicBool>>,
    }

    impl FakeProvider {
        fn new(id: &str, prefix: &str, priority: u16, delay_ms: u64) -> Self {
            Self {
                info: ProviderInfo {
                    id: id.into(),
                    name_ru: id.into(),
                    name_en: id.into(),
                    icon_id: "search".into(),
                    prefix: prefix.into(),
                    placeholder_ru: String::new(),
                    placeholder_en: String::new(),
                    supports_search: true,
                    supports_home_feed: true,
                    is_local: delay_ms <= 5,
                    explicit_only: false,
                    priority,
                },
                enabled_flag: Arc::new(AtomicBool::new(true)),
                delay: Duration::from_millis(delay_ms),
                items: vec![MediaItem {
                    id: format!("{id}-1"),
                    provider_id: id.into(),
                    title: format!("Result from {id}"),
                    subtitle: String::new(),
                    duration_sec: Some(120.0),
                    badge: id.to_ascii_uppercase(),
                    thumbnail_url: None,
                    kind: MediaKind::Video,
                    action: MediaAction::PlayNative {
                        uri: format!("uri://{id}/1"),
                    },
                    score: 500,
                }],
                fail_msg: None,
                observed_cancel: None,
            }
        }
    }

    impl MediaProvider for FakeProvider {
        fn info(&self) -> ProviderInfo {
            self.info.clone()
        }

        fn is_enabled(&self) -> bool {
            self.enabled_flag.load(Ordering::Acquire)
        }

        fn search<'a>(&'a self, req: SearchRequest) -> ProviderFuture<'a, Vec<MediaItem>> {
            let delay = self.delay;
            let items = self.items.clone();
            let fail = self.fail_msg.clone();
            let observed = self.observed_cancel.clone();
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if req.cancel.is_cancelled() {
                    if let Some(flag) = observed {
                        flag.store(true, Ordering::Release);
                    }
                    return Ok(Vec::new());
                }
                if let Some(msg) = fail {
                    anyhow::bail!("{msg}");
                }
                let mut res = items;
                for item in &mut res {
                    item.subtitle = req.query.clone();
                }
                res.truncate(req.limit);
                Ok(res)
            })
        }

        fn home_feed<'a>(
            &'a self,
            limit: usize,
            _cancel: SearchCancel,
        ) -> ProviderFuture<'a, Vec<MediaItem>> {
            let mut items = self.items.clone();
            items.truncate(limit);
            Box::pin(async move { Ok(items) })
        }
    }

    #[test]
    fn prefix_parser_handles_providers_and_protects_urls_and_paths() {
        let reg = MediaProviderRegistry::new();
        reg.register(Arc::new(FakeProvider::new("local", "loc:", 10, 0)));
        reg.register(Arc::new(FakeProvider::new("youtube", "yt", 20, 0)));

        assert_eq!(
            reg.parse_query("yt: sample track"),
            ParsedQuery {
                provider_override: Some("youtube".into()),
                clean_query: "sample track".into(),
            }
        );
        assert_eq!(
            reg.parse_query("LOC:sample video"),
            ParsedQuery {
                provider_override: Some("local".into()),
                clean_query: "sample video".into(),
            }
        );
        assert_eq!(
            reg.parse_query("https://www.youtube.com/watch?v=123"),
            ParsedQuery {
                provider_override: None,
                clean_query: "https://www.youtube.com/watch?v=123".into(),
            }
        );
        assert_eq!(
            reg.parse_query(r"C:\Media\Artist\Track.flac"),
            ParsedQuery {
                provider_override: None,
                clean_query: r"C:\Media\Artist\Track.flac".into(),
            }
        );
    }

    #[test]
    fn registry_sorts_toggles_and_merges_results() {
        let reg = MediaProviderRegistry::new();
        let dyn_flag = Arc::new(AtomicBool::new(true));
        let mut web = FakeProvider::new("web", "web:", 30, 0);
        web.enabled_flag = Arc::clone(&dyn_flag);
        reg.register(Arc::new(web));
        reg.register(Arc::new(FakeProvider::new("local", "loc:", 10, 0)));
        reg.register(Arc::new(FakeProvider::new("youtube", "yt:", 20, 0)));

        let ids: Vec<String> = reg.active_providers().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, vec!["local", "youtube", "web"]);

        dyn_flag.store(false, Ordering::Release);
        let ids: Vec<String> = reg.active_providers().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, vec!["local", "youtube"]);

        assert!(reg.set_enabled("youtube", false));
        let ids: Vec<String> = reg.active_providers().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, vec!["local"]);

        let merged = merge_search_results(
            vec![
                MediaItem {
                    id: "a".into(),
                    provider_id: "youtube".into(),
                    title: "YT Match".into(),
                    subtitle: String::new(),
                    duration_sec: None,
                    badge: "YT".into(),
                    thumbnail_url: None,
                    kind: MediaKind::Video,
                    action: MediaAction::PlayNative { uri: "u1".into() },
                    score: 800,
                },
                MediaItem {
                    id: "b".into(),
                    provider_id: "local".into(),
                    title: "Local Match".into(),
                    subtitle: String::new(),
                    duration_sec: None,
                    badge: "FLAC".into(),
                    thumbnail_url: None,
                    kind: MediaKind::Audio,
                    action: MediaAction::PlayNative { uri: "u2".into() },
                    score: 800,
                },
                MediaItem {
                    id: "b".into(),
                    provider_id: "local".into(),
                    title: "Local Match Dup".into(),
                    subtitle: String::new(),
                    duration_sec: None,
                    badge: "FLAC".into(),
                    thumbnail_url: None,
                    kind: MediaKind::Audio,
                    action: MediaAction::PlayNative { uri: "u2".into() },
                    score: 999,
                },
            ],
            |pid| reg.provider_priority(pid),
            10,
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].provider_id, "local");
        assert_eq!(merged[1].provider_id, "youtube");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_only_provider_is_isolated_from_all_mode() {
        let reg = MediaProviderRegistry::new();
        reg.register(Arc::new(FakeProvider::new("local", "loc:", 10, 1)));
        let mut dl = FakeProvider::new("yt-dlp", "dl:", 60, 1);
        dl.info.explicit_only = true;
        reg.register(Arc::new(dl));

        // В режиме «Все» (None) изолированный провайдер не опрашивается
        let (tx, rx) = mpsc::channel();
        reg.start_search(
            &Handle::current(),
            "alpha",
            None,
            5,
            Duration::from_secs(2),
            tx,
        );
        let mut seen = Vec::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(2)) {
            match ev {
                SearchEvent::ProviderResult { provider_id, .. } => seen.push(provider_id),
                SearchEvent::Completed { .. } => break,
                SearchEvent::ProviderError { error, .. } => panic!("{error}"),
            }
        }
        assert_eq!(seen, vec!["local"]);

        // При явном выборе пилюли (Some("yt-dlp")) или префиксе `dl:` — отвечает
        let (tx2, rx2) = mpsc::channel();
        reg.start_search(
            &Handle::current(),
            "https://example.com/v",
            Some("yt-dlp"),
            5,
            Duration::from_secs(2),
            tx2,
        );
        let mut seen2 = Vec::new();
        while let Ok(ev) = rx2.recv_timeout(Duration::from_secs(2)) {
            match ev {
                SearchEvent::ProviderResult { provider_id, .. } => seen2.push(provider_id),
                SearchEvent::Completed { .. } => break,
                SearchEvent::ProviderError { error, .. } => panic!("{error}"),
            }
        }
        assert_eq!(seen2, vec!["yt-dlp"]);

        let (tx3, rx3) = mpsc::channel();
        reg.start_search(
            &Handle::current(),
            "dl: https://example.com/v",
            None,
            5,
            Duration::from_secs(2),
            tx3,
        );
        let mut seen3 = Vec::new();
        while let Ok(ev) = rx3.recv_timeout(Duration::from_secs(2)) {
            match ev {
                SearchEvent::ProviderResult { provider_id, .. } => seen3.push(provider_id),
                SearchEvent::Completed { .. } => break,
                SearchEvent::ProviderError { error, .. } => panic!("{error}"),
            }
        }
        assert_eq!(seen3, vec!["yt-dlp"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incremental_search_emits_fast_provider_before_slow() {
        let reg = MediaProviderRegistry::new();
        reg.register(Arc::new(FakeProvider::new("local", "loc:", 10, 1)));
        reg.register(Arc::new(FakeProvider::new("youtube", "yt:", 20, 70)));

        let (tx, rx) = mpsc::channel();
        let req_id = reg.start_search(
            &Handle::current(),
            "alpha",
            None,
            10,
            Duration::from_secs(2),
            tx,
        );

        let mut order = Vec::new();
        let mut completed = false;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(2)) {
            match ev {
                SearchEvent::ProviderResult {
                    request_id,
                    provider_id,
                    items,
                    ..
                } => {
                    assert_eq!(request_id, req_id);
                    assert_eq!(items.len(), 1);
                    assert_eq!(items[0].subtitle, "alpha");
                    order.push(provider_id);
                }
                SearchEvent::Completed { request_id } => {
                    assert_eq!(request_id, req_id);
                    completed = true;
                    break;
                }
                SearchEvent::ProviderError { error, .. } => panic!("unexpected error: {error}"),
            }
        }

        assert!(completed);
        assert_eq!(order, vec!["local", "youtube"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn newer_search_cancels_stale_and_timeout_completes_cleanly() {
        let reg = MediaProviderRegistry::new();
        reg.register(Arc::new(FakeProvider::new("slow", "s:", 10, 300)));

        let (tx, rx) = mpsc::channel();
        let first_id = reg.start_search(
            &Handle::current(),
            "old",
            None,
            5,
            Duration::from_secs(2),
            tx.clone(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;

        let second_id = reg.start_search(
            &Handle::current(),
            "new",
            None,
            5,
            Duration::from_millis(40),
            tx,
        );
        assert!(second_id > first_id);

        let mut got_timeout = false;
        let mut completed = false;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(2)) {
            match ev {
                SearchEvent::ProviderResult { request_id, .. } => {
                    assert_ne!(request_id, first_id, "устаревший поиск не должен долетать");
                }
                SearchEvent::ProviderError {
                    request_id, error, ..
                } => {
                    assert_eq!(request_id, second_id);
                    assert!(error.contains("timeout"));
                    got_timeout = true;
                }
                SearchEvent::Completed { request_id } => {
                    assert_eq!(request_id, second_id);
                    completed = true;
                    break;
                }
            }
        }
        assert!(got_timeout);
        assert!(completed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn home_feed_returns_items() {
        let reg = MediaProviderRegistry::new();
        reg.register(Arc::new(FakeProvider::new("youtube", "yt:", 20, 1)));

        let (tx, rx) = mpsc::channel();
        let req_id = reg.start_home_feed(
            &Handle::current(),
            Some("youtube"),
            5,
            Duration::from_secs(1),
            tx,
        );

        let mut count = 0;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(1)) {
            match ev {
                SearchEvent::ProviderResult {
                    request_id, items, ..
                } => {
                    assert_eq!(request_id, req_id);
                    count += items.len();
                }
                SearchEvent::Completed { request_id } => {
                    assert_eq!(request_id, req_id);
                    break;
                }
                SearchEvent::ProviderError { error, .. } => panic!("{error}"),
            }
        }
        assert_eq!(count, 1);
    }
}
