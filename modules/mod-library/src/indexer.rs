use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::Accessor;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use opvs_core::SearchCancel;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use walkdir::{DirEntry, WalkDir};

pub const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "webm", "mov", "ts", "m4v", "wmv", "flv", "mpg", "mpeg",
];
pub const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "wav", "ogg", "opus", "m4a", "aac", "alac", "aiff", "aif", "wv", "ape", "mpc",
    "wma", "dsf", "dff", "cue",
];

const IGNORED_DIRS: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "windows",
    "program files",
    "program files (x86)",
    "node_modules",
    ".git",
    "target",
    "__pycache__",
];

const WATCH_COALESCE_MS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedMediaKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexedFile {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub folder: String,
    pub ext: String,
    pub is_audio: bool,
    pub duration_sec: f64,
    pub size_bytes: u64,
    pub modified_unix: u64,
    #[serde(skip)]
    pub(crate) search_blob: String,
}

impl IndexedFile {
    fn rebuild_search_blob(&mut self) {
        let mut parts = Vec::with_capacity(5);
        if !self.title.is_empty() {
            parts.push(self.title.as_str());
        }
        if !self.artist.is_empty() {
            parts.push(self.artist.as_str());
        }
        if !self.album.is_empty() {
            parts.push(self.album.as_str());
        }
        if !self.folder.is_empty() {
            parts.push(self.folder.as_str());
        }
        if !self.ext.is_empty() {
            parts.push(self.ext.as_str());
        }
        self.search_blob = parts.join(" ");
    }

    /// Короткий читаемый подзаголовок для карточек библиотеки и Омнибокса.
    pub fn display_subtitle(&self) -> String {
        match (self.artist.is_empty(), self.album.is_empty()) {
            (false, false) => format!("{} — {}", self.artist, self.album),
            (false, true) => self.artist.clone(),
            (true, false) => self.album.clone(),
            (true, true) => {
                if !self.folder.is_empty() {
                    self.folder.clone()
                } else if self.is_audio {
                    "Аудио".to_string()
                } else {
                    "Видео".to_string()
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStatus {
    pub folders: Vec<String>,
    pub total_files: usize,
    pub audio_files: usize,
    pub video_files: usize,
    pub scanning: bool,
    pub last_scan_ms: u64,
    pub version: u64,
}

#[derive(Default)]
struct IndexSnapshot {
    items: Vec<IndexedFile>,
    by_path: HashMap<String, usize>,
    audio_count: usize,
}

impl IndexSnapshot {
    fn from_items(mut items: Vec<IndexedFile>) -> Self {
        let mut by_path = HashMap::with_capacity(items.len());
        let mut audio_count = 0;
        let mut unique = Vec::with_capacity(items.len());
        for mut item in items.drain(..) {
            item.rebuild_search_blob();
            let key = path_key(&item.path);
            if by_path.contains_key(&key) {
                continue;
            }
            if item.is_audio {
                audio_count += 1;
            }
            by_path.insert(key, unique.len());
            unique.push(item);
        }
        Self {
            items: unique,
            by_path,
            audio_count,
        }
    }

    fn upsert(&mut self, mut item: IndexedFile) -> bool {
        item.rebuild_search_blob();
        let key = path_key(&item.path);
        if let Some(&idx) = self.by_path.get(&key) {
            let prev = &mut self.items[idx];
            if prev.size_bytes == item.size_bytes
                && prev.modified_unix == item.modified_unix
                && prev.title == item.title
                && prev.artist == item.artist
                && prev.album == item.album
            {
                return false;
            }
            if prev.is_audio && !item.is_audio {
                self.audio_count = self.audio_count.saturating_sub(1);
            } else if !prev.is_audio && item.is_audio {
                self.audio_count += 1;
            }
            *prev = item;
            true
        } else {
            if item.is_audio {
                self.audio_count += 1;
            }
            let idx = self.items.len();
            self.items.push(item);
            self.by_path.insert(key, idx);
            true
        }
    }

    fn remove_key(&mut self, key: &str) -> bool {
        let Some(idx) = self.by_path.remove(key) else {
            return false;
        };
        let removed = self.items.swap_remove(idx);
        if removed.is_audio {
            self.audio_count = self.audio_count.saturating_sub(1);
        }
        if idx < self.items.len() {
            let moved_key = path_key(&self.items[idx].path);
            self.by_path.insert(moved_key, idx);
        }
        true
    }

    fn remove_path_or_dir(&mut self, path_str: &str) -> bool {
        let key = path_key(path_str);
        if self.remove_key(&key) {
            return true;
        }
        let dir_prefix_bs = format!("{}\\", key.trim_end_matches(['\\', '/']));
        let dir_prefix_fs = format!("{}/", key.trim_end_matches(['\\', '/']));
        let before = self.items.len();
        self.items.retain(|it| {
            let k = path_key(&it.path);
            !k.starts_with(&dir_prefix_bs) && !k.starts_with(&dir_prefix_fs)
        });
        if self.items.len() == before {
            return false;
        }
        self.rebuild_indices();
        true
    }

    fn rebuild_indices(&mut self) {
        self.by_path.clear();
        self.audio_count = 0;
        for (idx, it) in self.items.iter().enumerate() {
            if it.is_audio {
                self.audio_count += 1;
            }
            self.by_path.insert(path_key(&it.path), idx);
        }
    }

    fn lookup_existing(&self, key: &str) -> Option<&IndexedFile> {
        self.by_path.get(key).and_then(|&idx| self.items.get(idx))
    }
}

#[derive(Serialize, Deserialize)]
struct DiskIndexCache {
    version: u32,
    items: Vec<IndexedFile>,
}

const CACHE_FORMAT_VERSION: u32 = 3;
const HTOA_MAX_DURATION_SEC: f64 = 3.0;
const HTOA_MAX_UNKNOWN_BYTES: u64 = 64 * 1024;

struct IndexerInner {
    cache_path: PathBuf,
    folders: RwLock<Vec<PathBuf>>,
    snapshot: RwLock<IndexSnapshot>,
    scanning: AtomicBool,
    scan_generation: AtomicU64,
    version: AtomicU64,
    last_scan_ms: AtomicU64,
    watcher: Mutex<Option<RecommendedWatcher>>,
}

/// Быстрый фоновый индексер локальных медиафайлов (`walkdir` + `notify` + `lofty` + `nucleo-matcher`).
#[derive(Clone)]
pub struct LocalIndexer {
    inner: Arc<IndexerInner>,
}

impl LocalIndexer {
    pub fn new(cache_path: PathBuf) -> Self {
        Self {
            inner: Arc::new(IndexerInner {
                cache_path,
                folders: RwLock::new(Vec::new()),
                snapshot: RwLock::new(IndexSnapshot::default()),
                scanning: AtomicBool::new(false),
                scan_generation: AtomicU64::new(0),
                version: AtomicU64::new(0),
                last_scan_ms: AtomicU64::new(0),
                watcher: Mutex::new(None),
            }),
        }
    }

    pub fn folders(&self) -> Vec<String> {
        self.inner
            .folders
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|p| clean_path_string(p))
            .collect()
    }

    pub fn status(&self) -> IndexStatus {
        let folders = self.folders();
        let snap = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let total = snap.items.len();
        let audio = snap.audio_count;
        IndexStatus {
            folders,
            total_files: total,
            audio_files: audio,
            video_files: total.saturating_sub(audio),
            scanning: self.inner.scanning.load(Ordering::Acquire),
            last_scan_ms: self.inner.last_scan_ms.load(Ordering::Acquire),
            version: self.inner.version.load(Ordering::Acquire),
        }
    }

    pub fn version(&self) -> u64 {
        self.inner.version.load(Ordering::Acquire)
    }

    pub fn all_files(&self) -> Vec<IndexedFile> {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .clone()
    }

    /// Обновляет список индексируемых папок, запускает живой вотчер и фоновый скан.
    pub fn set_folders(&self, raw_folders: &[String]) {
        let mut seen = HashSet::new();
        let mut normalized = Vec::new();
        for raw in raw_folders {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let pb = PathBuf::from(trimmed);
            let clean = clean_path_string(&pb);
            let key = path_key(&clean);
            if seen.insert(key) {
                normalized.push(PathBuf::from(clean));
            }
        }

        {
            let mut guard = self
                .inner
                .folders
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = normalized.clone();
        }

        // Останавливаем старый вотчер и отменяем прошлый скан
        self.stop_watcher();
        let gen = self.inner.scan_generation.fetch_add(1, Ordering::AcqRel) + 1;

        if normalized.is_empty() {
            {
                let mut snap = self
                    .inner
                    .snapshot
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                *snap = IndexSnapshot::default();
            }
            self.inner.scanning.store(false, Ordering::Release);
            self.inner.version.fetch_add(1, Ordering::AcqRel);
            return;
        }

        // 1. Запускаем живой вотчер синхронно, чтобы не терять события сразу после вызова
        self.start_watcher(&normalized);

        // 2. Запускаем фоновый скан walkdir + lofty с прогревом из кэша
        self.spawn_scan(normalized, gen);
    }

    /// Принудительный перескан текущих папок.
    pub fn rescan(&self) {
        let folders = self.folders();
        self.set_folders(&folders);
    }

    /// Полная остановка сканирования и живого вотчера (вызывать при выходе и отключении модуля).
    pub fn shutdown(&self) {
        self.inner.scan_generation.fetch_add(1, Ordering::AcqRel);
        self.inner.scanning.store(false, Ordering::Release);
        self.stop_watcher();
    }

    /// Текущий размер дискового кэша тегов `opvs_index_cache.json` в байтах.
    pub fn disk_cache_size_bytes(&self) -> u64 {
        fs::metadata(&self.inner.cache_path)
            .map(|m| m.len())
            .unwrap_or(0)
    }

    /// Удаляет дисковый кэш индекса (`opvs_index_cache.json`), возвращая освобождённый объём в байтах.
    pub fn clear_disk_cache(&self) -> u64 {
        let size = self.disk_cache_size_bytes();
        let _ = fs::remove_file(&self.inner.cache_path);
        let _ = fs::remove_file(self.inner.cache_path.with_extension("json.tmp"));
        size
    }

    pub fn contains_path(&self, path: &str) -> bool {
        let key = path_key(path);
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .by_path
            .contains_key(&key)
    }

    pub fn random_path(&self, seed: usize) -> Option<String> {
        let snap = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if snap.items.is_empty() {
            return None;
        }
        Some(snap.items[seed % snap.items.len()].path.clone())
    }

    /// Мгновенный fuzzy-поиск в памяти на `nucleo-matcher` с поддержкой отмены.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        cancel: &SearchCancel,
    ) -> Vec<(IndexedFile, u32)> {
        self.query_filtered(query, None, limit, cancel)
    }

    /// Строит видимое дерево папок строго из проиндексированных в памяти путей (0 обращений к диску).
    pub fn folder_tree(
        &self,
        only_audio: bool,
        expanded_keys: &HashSet<String>,
    ) -> Vec<crate::folder_tree::FolderTreeNode> {
        let folders = self.inner.folders.read().unwrap_or_else(|e| e.into_inner());
        let snap = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner());
        crate::folder_tree::build_tree(&folders, &snap.items, only_audio, expanded_keys)
    }

    /// Быстрая выборка с фильтром по типу (`Some(true)` = аудио, `Some(false)` = видео)
    /// и лимитом — клонирует не больше `limit` записей даже на базе из 100к файлов.
    pub fn query_filtered(
        &self,
        query: &str,
        only_audio: Option<bool>,
        limit: usize,
        cancel: &SearchCancel,
    ) -> Vec<(IndexedFile, u32)> {
        self.query_filtered_in_folder(query, only_audio, None, limit, cancel)
    }

    /// Выборка с фильтром по типу и опциональной папке (рекурсивно по префиксу пути).
    pub fn query_filtered_in_folder(
        &self,
        query: &str,
        only_audio: Option<bool>,
        folder_key: Option<&str>,
        limit: usize,
        cancel: &SearchCancel,
    ) -> Vec<(IndexedFile, u32)> {
        self.query_filtered_impl(query, only_audio, folder_key, Some(limit.max(1)), cancel)
    }

    /// Полная отфильтрованная выборка без жёсткого лимита (для виртуального окна Библиотеки).
    pub fn query_all_filtered_in_folder(
        &self,
        query: &str,
        only_audio: Option<bool>,
        folder_key: Option<&str>,
        cancel: &SearchCancel,
    ) -> Vec<IndexedFile> {
        self.query_filtered_impl(query, only_audio, folder_key, None, cancel)
            .into_iter()
            .map(|(f, _)| f)
            .collect()
    }

    fn query_filtered_impl(
        &self,
        query: &str,
        only_audio: Option<bool>,
        folder_key: Option<&str>,
        limit: Option<usize>,
        cancel: &SearchCancel,
    ) -> Vec<(IndexedFile, u32)> {
        let trimmed = query.trim();
        let folder_filter = folder_key.map(str::trim).filter(|s| !s.is_empty());
        let snap = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner());

        if snap.items.is_empty() || cancel.is_cancelled() {
            return Vec::new();
        }

        if trimmed.is_empty() {
            let iter = snap
                .items
                .iter()
                .filter(|it| only_audio.map(|a| it.is_audio == a).unwrap_or(true))
                .filter(|it| {
                    folder_filter
                        .map(|fk| crate::folder_tree::path_is_in_folder(&it.path, fk))
                        .unwrap_or(true)
                });
            let mut out = Vec::new();
            for (i, it) in iter.enumerate() {
                if let Some(max_items) = limit {
                    if i >= max_items {
                        break;
                    }
                }
                out.push((it.clone(), 5_000u32.saturating_sub(i as u32)));
            }
            return out;
        }

        let pattern = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let mut blob_buf = Vec::with_capacity(128);
        let mut title_buf = Vec::with_capacity(64);
        let mut scored: Vec<(usize, u32)> = Vec::new();

        for (idx, item) in snap.items.iter().enumerate() {
            if (idx & 511) == 0 && cancel.is_cancelled() {
                return Vec::new();
            }
            if let Some(want_audio) = only_audio {
                if item.is_audio != want_audio {
                    continue;
                }
            }
            if let Some(fk) = folder_filter {
                if !crate::folder_tree::path_is_in_folder(&item.path, fk) {
                    continue;
                }
            }
            let blob_hay = Utf32Str::new(&item.search_blob, &mut blob_buf);
            if let Some(base_score) = pattern.score(blob_hay, &mut matcher) {
                let title_hay = Utf32Str::new(&item.title, &mut title_buf);
                let title_bonus = pattern
                    .score(title_hay, &mut matcher)
                    .map(|s| s.saturating_add(4_000))
                    .unwrap_or(0);
                let total = base_score.saturating_add(title_bonus).min(90_000);
                scored.push((idx, total));
            }
        }

        if cancel.is_cancelled() {
            return Vec::new();
        }

        scored.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| snap.items[a.0].title.cmp(&snap.items[b.0].title))
        });
        if let Some(max_items) = limit {
            scored.truncate(max_items);
        }

        scored
            .into_iter()
            .map(|(idx, score)| (snap.items[idx].clone(), score))
            .collect()
    }

    fn stop_watcher(&self) {
        let prev = self
            .inner
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(prev);
    }

    fn start_watcher(&self, folders: &[PathBuf]) {
        let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();

        let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                if !event.paths.is_empty() {
                    let _ = tx.send(event.paths);
                }
            }
        });

        let mut watcher = match watcher_res {
            Ok(w) => w,
            Err(err) => {
                warn!("mod-library: не удалось инициализировать notify watcher: {err}");
                return;
            }
        };

        let mut watched_any = false;
        for dir in folders {
            if !dir.is_dir() {
                continue;
            }
            match watcher.watch(dir, RecursiveMode::Recursive) {
                Ok(()) => watched_any = true,
                Err(err) => warn!(
                    "mod-library: не удалось подписаться на папку {}: {err}",
                    dir.display()
                ),
            }
        }

        if !watched_any {
            return;
        }

        {
            let mut slot = self.inner.watcher.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(watcher);
        }

        let inner = Arc::clone(&self.inner);
        let _ = std::thread::Builder::new()
            .name("opvs-index-watch".into())
            .spawn(move || {
                watch_worker_loop(inner, rx);
            });
    }

    fn spawn_scan(&self, folders: Vec<PathBuf>, generation: u64) {
        let inner = Arc::clone(&self.inner);
        inner.scanning.store(true, Ordering::Release);

        if let Err(err) = std::thread::Builder::new()
            .name("opvs-indexer".into())
            .spawn(move || {
                run_full_scan(&inner, &folders, generation);
            })
        {
            warn!("mod-library: не удалось запустить поток индексации: {err}");
            self.inner.scanning.store(false, Ordering::Release);
        }
    }
}

fn watch_worker_loop(inner: Arc<IndexerInner>, rx: mpsc::Receiver<Vec<PathBuf>>) {
    while let Ok(first_batch) = rx.recv() {
        let mut pending: Vec<PathBuf> = first_batch;
        // Схлопываем пачку файловых событий (например, копирование альбома)
        while let Ok(more) = rx.recv_timeout(Duration::from_millis(WATCH_COALESCE_MS)) {
            pending.extend(more);
            if pending.len() > 4096 {
                break;
            }
        }

        // Дедупликация путей в пачке
        let mut unique_paths = Vec::new();
        let mut seen = HashSet::new();
        for p in pending {
            let key = path_key(&clean_path_string(&p));
            if seen.insert(key) {
                unique_paths.push(p);
            }
        }

        let mut upserts = Vec::new();
        let mut removals = Vec::new();

        for path in unique_paths {
            if path.is_file() {
                if let Some(kind) = classify_media_ext(&path) {
                    let existing = {
                        let snap = inner.snapshot.read().unwrap_or_else(|e| e.into_inner());
                        snap.lookup_existing(&path_key(&clean_path_string(&path)))
                            .cloned()
                    };
                    if let Some(item) = inspect_file(&path, kind, existing.as_ref()) {
                        upserts.push(item);
                    }
                }
            } else if path.is_dir() {
                for entry in WalkDir::new(&path)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|e| !is_ignored_dir(e))
                    .filter_map(|e| e.ok())
                {
                    if entry.file_type().is_file() {
                        if let Some(kind) = classify_media_ext(entry.path()) {
                            let existing = {
                                let snap = inner.snapshot.read().unwrap_or_else(|e| e.into_inner());
                                snap.lookup_existing(&path_key(&clean_path_string(entry.path())))
                                    .cloned()
                            };
                            if let Some(item) = inspect_file(entry.path(), kind, existing.as_ref())
                            {
                                upserts.push(item);
                            }
                        }
                    }
                }
            } else {
                removals.push(clean_path_string(&path));
            }
        }

        let mut changed = false;
        if !upserts.is_empty() || !removals.is_empty() {
            let mut snap = inner.snapshot.write().unwrap_or_else(|e| e.into_inner());
            for rem in removals {
                if snap.remove_path_or_dir(&rem) {
                    changed = true;
                }
            }
            for item in upserts {
                if snap.upsert(item) {
                    changed = true;
                }
            }
        }

        if changed {
            inner.version.fetch_add(1, Ordering::AcqRel);
            save_cache_snapshot(&inner);
        }
    }
}

fn run_full_scan(inner: &IndexerInner, folders: &[PathBuf], generation: u64) {
    let started = Instant::now();

    // Подгружаем кэш с диска + текущий in-memory снимок, чтобы не перечитывать теги неизменённых файлов
    let mut cache_map: HashMap<String, IndexedFile> = HashMap::new();
    for item in load_cache_items(&inner.cache_path) {
        cache_map.insert(path_key(&item.path), item);
    }
    {
        let snap = inner.snapshot.read().unwrap_or_else(|e| e.into_inner());
        for item in &snap.items {
            cache_map.insert(path_key(&item.path), item.clone());
        }
    }

    let mut discovered: Vec<(PathBuf, IndexedMediaKind)> = Vec::new();
    let mut visited = 0usize;

    for root in folders {
        if inner.scan_generation.load(Ordering::Acquire) != generation {
            return;
        }
        if !root.is_dir() {
            warn!("mod-library: папка не найдена, пропуск: {}", root.display());
            continue;
        }

        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
            .filter_map(|e| e.ok())
        {
            visited += 1;
            if (visited & 63) == 0 && inner.scan_generation.load(Ordering::Acquire) != generation {
                return;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(kind) = classify_media_ext(entry.path()) {
                discovered.push((entry.into_path(), kind));
            }
        }
    }

    if inner.scan_generation.load(Ordering::Acquire) != generation {
        return;
    }

    // Отсеиваем только монолитные образы (1 файл + >=2 треков в .cue) ДО чтения тегов lofty.
    // Многофайловые .cue-рипы оставляем в индексе, чтобы отдельные песни искались в Омнибоксе.
    let mut hidden_cue_images: HashSet<String> = HashSet::new();
    for (path, _) in &discovered {
        let is_cue = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("cue"))
            .unwrap_or(false);
        if is_cue {
            if let Some(img) = cue_monolith_image(path) {
                hidden_cue_images.insert(path_key(&clean_path_string(&img)));
            }
        }
    }

    let mut found = Vec::with_capacity(discovered.len());
    for (idx, (path, kind)) in discovered.into_iter().enumerate() {
        if (idx & 63) == 0 && inner.scan_generation.load(Ordering::Acquire) != generation {
            return;
        }
        let clean = clean_path_string(&path);
        let key = path_key(&clean);
        let is_cue = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("cue"))
            .unwrap_or(false);
        if !is_cue && hidden_cue_images.contains(&key) {
            continue;
        }
        let cached = cache_map.get(&key);
        if let Some(item) = inspect_file(&path, kind, cached) {
            found.push(item);
        }
    }

    if inner.scan_generation.load(Ordering::Acquire) != generation {
        return;
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let total_found = found.len();
    {
        let mut snap = inner.snapshot.write().unwrap_or_else(|e| e.into_inner());
        *snap = IndexSnapshot::from_items(found);
    }

    inner.last_scan_ms.store(elapsed_ms, Ordering::Release);
    inner.scanning.store(false, Ordering::Release);
    inner.version.fetch_add(1, Ordering::AcqRel);
    save_cache_snapshot(inner);

    info!(
        files = total_found,
        folders = folders.len(),
        elapsed_ms,
        "mod-library: индексация завершена"
    );
}

fn load_cache_items(cache_path: &Path) -> Vec<IndexedFile> {
    let Ok(raw) = fs::read_to_string(cache_path) else {
        return Vec::new();
    };
    match serde_json::from_str::<DiskIndexCache>(&raw) {
        Ok(cache) if cache.version == CACHE_FORMAT_VERSION => cache.items,
        _ => Vec::new(),
    }
}

fn save_cache_snapshot(inner: &IndexerInner) {
    let items = inner
        .snapshot
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .items
        .clone();
    let payload = DiskIndexCache {
        version: CACHE_FORMAT_VERSION,
        items,
    };
    if let Ok(json) = serde_json::to_string(&payload) {
        if let Some(parent) = inner.cache_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let tmp = inner.cache_path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_ok() {
            if fs::rename(&tmp, &inner.cache_path).is_err() {
                let _ = fs::write(&inner.cache_path, json);
                let _ = fs::remove_file(&tmp);
            }
        } else if let Err(err) = fs::write(&inner.cache_path, json) {
            warn!(
                "mod-library: не удалось сохранить кэш индекса {}: {err}",
                inner.cache_path.display()
            );
        }
    }
}

fn is_mpeg_ts_file(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 377];
    let Ok(n) = std::io::Read::read(&mut file, &mut buf) else {
        return false;
    };
    if n < 188 {
        return false;
    }
    if buf[0] == 0x47 {
        return n == 188 || buf[188] == 0x47;
    }
    if n >= 192 && buf[4] == 0x47 {
        return n <= 196 || buf[196] == 0x47;
    }
    false
}

pub fn classify_media_ext(path: &Path) -> Option<IndexedMediaKind> {
    let ext = path.extension()?.to_str()?;
    if AUDIO_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        Some(IndexedMediaKind::Audio)
    } else if VIDEO_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        if ext.eq_ignore_ascii_case("ts") && !is_mpeg_ts_file(path) {
            return None;
        }
        Some(IndexedMediaKind::Video)
    } else {
        None
    }
}

fn is_ignored_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let Some(name) = entry.file_name().to_str() else {
        return false;
    };
    if name.starts_with('.') {
        return true;
    }
    let low = name.to_ascii_lowercase();
    IGNORED_DIRS.iter().any(|d| *d == low)
}

pub fn clean_path_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

pub fn path_key(path_str: &str) -> String {
    let trimmed = path_str.strip_prefix(r"\\?\").unwrap_or(path_str);
    #[cfg(windows)]
    {
        trimmed.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

fn has_htoa_token(stem: &str) -> bool {
    stem.split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok.eq_ignore_ascii_case("htoa"))
}

fn is_htoa_audio_name(path: &Path) -> bool {
    let is_cue = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false);
    if is_cue {
        return false;
    }
    path.file_stem()
        .map(|s| has_htoa_token(&s.to_string_lossy()))
        .unwrap_or(false)
}

fn is_empty_htoa_decision(size_bytes: u64, duration_sec: f64) -> bool {
    if size_bytes == 0 {
        return true;
    }
    if duration_sec.is_finite() && duration_sec > 0.0 {
        duration_sec < HTOA_MAX_DURATION_SEC
    } else {
        size_bytes <= HTOA_MAX_UNKNOWN_BYTES
    }
}

/// Возвращает `true`, если аудиофайл — пустой или короткий прегэп-рип HTOA (например `00. (HTOA).flac`).
/// Реальные скрытые треки (>= 3 сек либо > 64 КБ при неизвестной длительности) не отсеиваются.
pub fn is_empty_htoa_audio(path: &Path) -> bool {
    if !is_htoa_audio_name(path) {
        return false;
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let size_bytes = meta.len();
    if size_bytes == 0 {
        return true;
    }
    let duration_sec = Probe::open(path)
        .ok()
        .and_then(|p| p.read().ok())
        .map(|t| t.properties().duration().as_secs_f64())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0);
    is_empty_htoa_decision(size_bytes, duration_sec)
}

fn inspect_file(
    path: &Path,
    kind: IndexedMediaKind,
    cached: Option<&IndexedFile>,
) -> Option<IndexedFile> {
    let meta = fs::metadata(path).ok()?;
    let size_bytes = meta.len();
    let modified_unix = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let clean = clean_path_string(path);

    if let Some(prev) = cached {
        if prev.size_bytes == size_bytes && prev.modified_unix == modified_unix {
            if kind == IndexedMediaKind::Audio
                && is_htoa_audio_name(path)
                && is_empty_htoa_decision(size_bytes, prev.duration_sec)
            {
                return None;
            }
            let mut reused = prev.clone();
            reused.path = clean;
            reused.rebuild_search_blob();
            return Some(reused);
        }
    }

    let is_audio = kind == IndexedMediaKind::Audio;
    let is_htoa = is_audio && is_htoa_audio_name(path);
    if is_htoa && size_bytes == 0 {
        return None;
    }

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| if is_audio { "AUD".into() } else { "VID".into() });
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| clean.clone());
    let folder = path
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (title, artist, album, duration_sec) = if is_audio {
        read_audio_tags(path, stem)
    } else {
        (stem, String::new(), String::new(), 0.0)
    };

    if is_htoa && is_empty_htoa_decision(size_bytes, duration_sec) {
        return None;
    }

    let mut item = IndexedFile {
        path: clean,
        title,
        artist,
        album,
        folder,
        ext,
        is_audio,
        duration_sec,
        size_bytes,
        modified_unix,
        search_blob: String::new(),
    };
    item.rebuild_search_blob();
    Some(item)
}

fn decode_cue_utf8_or_cp1251(bytes: &[u8]) -> String {
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(stripped) {
        return s.to_string();
    }
    let mut out = String::with_capacity(stripped.len());
    for &b in stripped {
        let ch = match b {
            0x00..=0x7F => b as char,
            0xA8 => 'Ё',
            0xB8 => 'ё',
            0xAB => '«',
            0xBB => '»',
            0x96 => '–',
            0x97 => '—',
            0xB9 => '№',
            0xC0..=0xDF => char::from_u32(0x0410 + (b - 0xC0) as u32).unwrap_or(' '),
            0xE0..=0xFF => char::from_u32(0x0430 + (b - 0xE0) as u32).unwrap_or(' '),
            _ => ' ',
        };
        out.push(ch);
    }
    out
}

fn cue_unquote(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].trim().to_string();
        }
    }
    trimmed.trim_matches('"').trim().to_string()
}

/// Возвращает путь аудио-образа, только если `.cue` описывает единый монолитный образ (1 `FILE` и >= 2 `TRACK`).
fn cue_monolith_image(cue_path: &Path) -> Option<PathBuf> {
    let bytes = fs::read(cue_path).ok()?;
    let text = decode_cue_utf8_or_cp1251(&bytes);
    let dir = cue_path.parent()?;
    let mut track_count = 0usize;
    let mut unique_files: Vec<String> = Vec::new();

    for line in text.lines().map(str::trim) {
        if line
            .as_bytes()
            .get(..5)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"TRACK"))
        {
            track_count += 1;
        } else if line
            .as_bytes()
            .get(..4)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"FILE"))
        {
            let fname = cue_unquote(&line[4..]);
            if !fname.is_empty()
                && !unique_files
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&fname))
            {
                unique_files.push(fname);
            }
        }
    }

    if track_count < 2 || unique_files.len() != 1 {
        return None;
    }

    let raw = &unique_files[0];
    let direct = dir.join(raw);
    if direct.is_file() {
        return Some(direct);
    }
    if let Some(stem) = Path::new(raw).file_stem().and_then(|s| s.to_str()) {
        for ext in [
            "flac", "wv", "ape", "wav", "m4a", "alac", "mp3", "ogg", "opus",
        ] {
            let cand = dir.join(format!("{stem}.{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn read_cue_tags(path: &Path, fallback_title: String) -> (String, String, String, f64) {
    let Ok(bytes) = fs::read(path) else {
        return (fallback_title, String::new(), String::new(), 0.0);
    };
    let text = decode_cue_utf8_or_cp1251(&bytes);
    let mut album = String::new();
    let mut performer = String::new();
    for line in text.lines().map(str::trim) {
        if line
            .as_bytes()
            .get(..5)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"TRACK"))
        {
            break;
        }
        if line
            .as_bytes()
            .get(..5)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"TITLE"))
        {
            album = cue_unquote(&line[5..]);
        } else if line
            .as_bytes()
            .get(..9)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"PERFORMER"))
        {
            performer = cue_unquote(&line[9..]);
        }
    }
    let title = if album.is_empty() {
        fallback_title
    } else {
        album.clone()
    };
    (title, performer, album, 0.0)
}

const CP1251_HIGH: [char; 128] = [
    'Ђ', 'Ѓ', '‚', 'ѓ', '„', '…', '†', '‡', '€', '‰', 'Љ', '‹', 'Њ', 'Ќ', 'Ћ', 'Џ', 'ђ', '‘', '’',
    '“', '”', '•', '–', '—', ' ', '™', 'љ', '›', 'њ', 'ќ', 'ћ', 'џ', '\u{00A0}', 'Ў', 'ў', 'Ј',
    '¤', 'Ґ', '¦', '§', 'Ё', '©', 'Є', '«', '¬', '\u{00AD}', '®', 'Ї', '°', '±', 'І', 'і', 'ґ',
    'µ', '¶', '·', 'ё', '№', 'є', '»', 'ј', 'Ѕ', 'ѕ', 'ї', 'А', 'Б', 'В', 'Г', 'Д', 'Е', 'Ж', 'З',
    'И', 'Й', 'К', 'Л', 'М', 'Н', 'О', 'П', 'Р', 'С', 'Т', 'У', 'Ф', 'Х', 'Ц', 'Ч', 'Ш', 'Щ', 'Ъ',
    'Ы', 'Ь', 'Э', 'Ю', 'Я', 'а', 'б', 'в', 'г', 'д', 'е', 'ж', 'з', 'и', 'й', 'к', 'л', 'м', 'н',
    'о', 'п', 'р', 'с', 'т', 'у', 'ф', 'х', 'ц', 'ч', 'ш', 'щ', 'ъ', 'ы', 'ь', 'э', 'ю', 'я',
];

fn is_cp1251_letter_cp(cp: u32) -> bool {
    matches!(cp, 0xC0..=0xFF | 0xA8 | 0xB8)
}

fn is_allowed_extra_punct(c: char) -> bool {
    matches!(
        c,
        '–' | '—' | '…' | '‘' | '’' | '“' | '”' | '•' | '™' | '€' | '№' | '«' | '»'
    )
}

fn fix_cp1251_mojibake(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.is_ascii() {
        return trimmed.to_string();
    }

    let mut has_high = false;
    for c in trimmed.chars() {
        let cp = c as u32;
        if (0x0400..=0x04FF).contains(&cp) {
            return trimmed.to_string();
        }
        if cp > 0xFF && !is_allowed_extra_punct(c) {
            return trimmed.to_string();
        }
        if is_cp1251_letter_cp(cp) {
            has_high = true;
        }
    }
    if !has_high {
        return trimmed.to_string();
    }

    let mut found_mojibake_word = false;
    let mut tok_ascii = 0usize;
    let mut tok_cp1251 = 0usize;
    let mut tok_real_alpha = 0usize;

    let flush_token = |a: &mut usize, h: &mut usize, r: &mut usize, found: &mut bool| {
        if *a == 0 && *h >= 2 && *r >= 1 {
            *found = true;
        }
        *a = 0;
        *h = 0;
        *r = 0;
    };

    for c in trimmed.chars() {
        let cp = c as u32;
        if c.is_ascii_alphabetic() {
            tok_ascii += 1;
        } else if is_cp1251_letter_cp(cp) {
            tok_cp1251 += 1;
            if !matches!(cp, 0xA8 | 0xB8 | 0xD7 | 0xF7) {
                tok_real_alpha += 1;
            }
        } else {
            flush_token(
                &mut tok_ascii,
                &mut tok_cp1251,
                &mut tok_real_alpha,
                &mut found_mojibake_word,
            );
            if found_mojibake_word {
                break;
            }
        }
    }
    flush_token(
        &mut tok_ascii,
        &mut tok_cp1251,
        &mut tok_real_alpha,
        &mut found_mojibake_word,
    );

    if !found_mojibake_word {
        return trimmed.to_string();
    }

    let mut out = String::with_capacity(trimmed.len() * 2);
    for c in trimmed.chars() {
        let cp = c as u32;
        if (0x80..=0xFF).contains(&cp) {
            out.push(CP1251_HIGH[(cp - 0x80) as usize]);
        } else {
            out.push(c);
        }
    }
    out
}

fn read_audio_tags(path: &Path, fallback_title: String) -> (String, String, String, f64) {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false)
    {
        return read_cue_tags(path, fallback_title);
    }
    let Ok(probe) = Probe::open(path) else {
        return (fallback_title, String::new(), String::new(), 0.0);
    };
    let Ok(tagged) = probe.read() else {
        return (fallback_title, String::new(), String::new(), 0.0);
    };

    let dur_raw = tagged.properties().duration().as_secs_f64();
    let duration_sec = if dur_raw.is_finite() && dur_raw > 0.0 {
        dur_raw
    } else {
        0.0
    };

    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let title = tag
        .and_then(|t| t.title())
        .map(|s| fix_cp1251_mojibake(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_title);
    let artist = tag
        .and_then(|t| t.artist())
        .map(|s| fix_cp1251_mojibake(&s))
        .unwrap_or_default();
    let album = tag
        .and_then(|t| t.album())
        .map(|s| fix_cp1251_mojibake(&s))
        .unwrap_or_default();

    (title, artist, album, duration_sec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "opvs_idx_test_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_until<F: Fn() -> bool>(timeout_ms: u64, pred: F) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        pred()
    }

    #[test]
    fn indexer_fixes_cp1251_mp3_tags() {
        assert_eq!(fix_cp1251_mojibake("ÂÅÑü"), "ВЕСь");
        assert_eq!(
            fix_cp1251_mojibake("Ìîã (Masta beatz prod.)"),
            "Мог (Masta beatz prod.)"
        );
        assert_eq!(fix_cp1251_mojibake("Café del Mar"), "Café del Mar");
    }

    #[test]
    fn path_key_strips_verbatim_prefix() {
        let clean = clean_path_string(Path::new(r"\\?\D:\Music\Sample Artist\Album.flac"));
        assert_eq!(clean, r"D:\Music\Sample Artist\Album.flac");
        #[cfg(windows)]
        assert_eq!(
            path_key(r"\\?\D:\Music\Track.flac"),
            path_key("d:/music/track.flac")
        );
    }

    #[test]
    fn snapshot_swap_remove_keeps_by_path_consistent() {
        let mk = |p: &str, audio: bool| IndexedFile {
            path: p.into(),
            title: p.into(),
            artist: String::new(),
            album: String::new(),
            folder: String::new(),
            ext: if audio { "FLAC".into() } else { "MKV".into() },
            is_audio: audio,
            duration_sec: 0.0,
            size_bytes: 1,
            modified_unix: 1,
            search_blob: String::new(),
        };
        let mut snap = IndexSnapshot::from_items(vec![
            mk("a.flac", true),
            mk("b.mkv", false),
            mk("c.flac", true),
        ]);
        assert_eq!(snap.items.len(), 3);
        assert_eq!(snap.audio_count, 2);

        assert!(snap.remove_path_or_dir("a.flac"));
        assert_eq!(snap.items.len(), 2);
        assert_eq!(snap.audio_count, 1);
        assert!(snap.lookup_existing(&path_key("c.flac")).is_some());
        assert!(snap.lookup_existing(&path_key("b.mkv")).is_some());
        assert!(snap.remove_path_or_dir("c.flac"));
        assert_eq!(snap.items.len(), 1);
        assert_eq!(snap.audio_count, 0);
    }

    #[test]
    fn scan_indexes_nested_media_skips_junk_and_persists_cache() {
        let root = make_temp_dir("scan");
        let music = root.join("Sample OST");
        let series = root.join("Series").join("Sample Show");
        let git_dir = root.join(".git");
        fs::create_dir_all(&music).unwrap();
        fs::create_dir_all(&series).unwrap();
        fs::create_dir_all(&git_dir).unwrap();

        fs::write(music.join("Signal Pulse.flac"), b"fake-flac").unwrap();
        fs::write(series.join("Sample Show E01.mkv"), b"fake-mkv").unwrap();
        fs::write(root.join("readme.txt"), b"ignore").unwrap();
        fs::write(git_dir.join("ignored.mkv"), b"ignore").unwrap();

        let cache_file = root.join("cache.json");
        let indexer = LocalIndexer::new(cache_file.clone());
        indexer.set_folders(&[root.to_string_lossy().into_owned()]);

        assert!(wait_until(3000, || {
            let st = indexer.status();
            !st.scanning && st.version > 0
        }));

        let st = indexer.status();
        assert_eq!(st.total_files, 2);
        assert_eq!(st.audio_files, 1);
        assert_eq!(st.video_files, 1);
        assert!(cache_file.exists());

        // Fuzzy-поиск на nucleo-matcher (латиница + сокращение)
        let cancel = SearchCancel::new();
        let hits = indexer.search("sig pul", 10, &cancel);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.title, "Signal Pulse");

        let hits_series = indexer.search("show", 10, &cancel);
        assert_eq!(hits_series.len(), 1);
        assert_eq!(hits_series[0].0.ext, "MKV");

        // Повторная загрузка из кэша
        indexer.shutdown();
        let indexer2 = LocalIndexer::new(cache_file.clone());
        indexer2.set_folders(&[root.to_string_lossy().into_owned()]);
        assert!(wait_until(3000, || {
            let st = indexer2.status();
            !st.scanning && st.version > 0
        }));
        assert_eq!(indexer2.status().total_files, 2);
        assert!(indexer2.disk_cache_size_bytes() > 0);
        assert!(indexer2.clear_disk_cache() > 0);
        assert_eq!(indexer2.disk_cache_size_bytes(), 0);
        assert!(!cache_file.exists());
        indexer2.shutdown();

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nucleo_search_ranks_title_above_folder_and_supports_cyrillic() {
        let indexer = LocalIndexer::new(PathBuf::from("unused_cache.json"));
        let make = |path: &str, title: &str, artist: &str, folder: &str| IndexedFile {
            path: path.into(),
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
            folder: folder.into(),
            ext: "FLAC".into(),
            is_audio: true,
            duration_sec: 240.0,
            size_bytes: 10,
            modified_unix: 10,
            search_blob: String::new(),
        };

        {
            let mut snap = indexer.inner.snapshot.write().unwrap();
            *snap = IndexSnapshot::from_items(vec![
                make("1.flac", "Random Track", "Unknown", "Alpha Folder"),
                make("2.flac", "Alpha — Signal Pulse", "Sample Artist", "OST"),
                make("3.flac", "Тестовый сериал 01", "", "Сериалы"),
            ]);
        }

        let cancel = SearchCancel::new();
        let res = indexer.search("alpha", 10, &cancel);
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].0.title, "Alpha — Signal Pulse");
        assert!(res[0].1 > res[1].1);

        let ru = indexer.search("тестовый", 10, &cancel);
        assert_eq!(ru.len(), 1);
        assert_eq!(ru[0].0.title, "Тестовый сериал 01");

        let all = indexer.query_all_filtered_in_folder("", Some(true), None, &cancel);
        assert_eq!(all.len(), 3);

        cancel.cancel();
        assert!(indexer.search("alpha", 10, &cancel).is_empty());
    }

    #[test]
    fn live_watcher_detects_new_and_deleted_files() {
        let root = make_temp_dir("watch");
        let cache_file = root.join("watch_cache.json");
        let indexer = LocalIndexer::new(cache_file);
        indexer.set_folders(&[root.to_string_lossy().into_owned()]);

        assert!(wait_until(3000, || {
            let st = indexer.status();
            !st.scanning && st.version > 0
        }));
        assert_eq!(indexer.status().total_files, 0);

        let added = root.join("New Episode 01.mkv");
        fs::write(&added, b"video-data").unwrap();
        assert!(
            wait_until(3000, || indexer.status().total_files == 1),
            "вотчер должен подхватить новый файл"
        );

        fs::remove_file(&added).unwrap();
        assert!(
            wait_until(3000, || indexer.status().total_files == 0),
            "вотчер должен удалить пропавший файл из индекса"
        );

        indexer.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cue_sheet_hides_monolith_image_but_keeps_multifile_tracks() {
        let root = make_temp_dir("cue_dedup");
        let mono = root.join("Monolith");
        let multi = root.join("MultiFile");
        fs::create_dir_all(&mono).unwrap();
        fs::create_dir_all(&multi).unwrap();

        // 1. Монолитный образ (1 FLAC + 2 трека в CUE) — образ скрываем
        fs::write(mono.join("Album.flac"), b"image-bytes").unwrap();
        fs::write(
                    mono.join("Album.cue"),
                    "PERFORMER \"Sample Artist\"\nTITLE \"Sample Album\"\nFILE \"Album.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Track One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Track Two\"\n    INDEX 01 04:17:00\n",
                )
                .unwrap();

        // 2. Многофайловый CUE (треки уже отдельными FLAC) — треки остаются доступными в поиске
        fs::write(multi.join("01. Track.flac"), b"t1").unwrap();
        fs::write(multi.join("02. Track.flac"), b"t2").unwrap();
        fs::write(
                    multi.join("MultiAlbum.cue"),
                    "TITLE \"MultiAlbum\"\nFILE \"01. Track.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\nFILE \"02. Track.flac\" WAVE\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:00:00\n",
                )
                .unwrap();

        let indexer = LocalIndexer::new(root.join("cache.json"));
        indexer.set_folders(&[root.to_string_lossy().into_owned()]);
        assert!(wait_until(3000, || {
            let st = indexer.status();
            !st.scanning && st.version > 0
        }));

        let files = indexer.all_files();
        assert_eq!(
            files.len(),
            4,
            "Album.cue + MultiAlbum.cue + 01.Track + 02.Track"
        );
        assert!(files
            .iter()
            .any(|f| f.ext == "CUE" && f.title == "Sample Album"));
        assert!(!files.iter().any(|f| f.path.ends_with("Album.flac")));
        assert!(files.iter().any(|f| f.path.ends_with("01. Track.flac")));
        assert!(files.iter().any(|f| f.path.ends_with("02. Track.flac")));

        indexer.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn htoa_filter_skips_empty_pregaps_and_keeps_real_hidden_tracks() {
        assert!(has_htoa_token("00. (HTOA)"));
        assert!(has_htoa_token("00_htoa"));
        assert!(!has_htoa_token("MyHtoaSong"));

        assert!(is_empty_htoa_decision(0, 0.0));
        assert!(is_empty_htoa_decision(12_000, 0.0));
        assert!(!is_empty_htoa_decision(128 * 1024, 0.0));
        assert!(is_empty_htoa_decision(200_000, 1.8));
        assert!(!is_empty_htoa_decision(50_000, 12.5));

        let root = make_temp_dir("htoa_filter");
        let empty_htoa = root.join("00. (HTOA).flac");
        let big_htoa = root.join("00. Hidden (HTOA).flac");
        let track1 = root.join("01. Track.flac");
        let htoa_cue = root.join("Album (HTOA).cue");

        fs::write(&empty_htoa, b"stub").unwrap();
        fs::write(&big_htoa, vec![0u8; 80 * 1024]).unwrap();
        fs::write(&track1, b"t1").unwrap();
        fs::write(&htoa_cue, b"TITLE \"Album\"\n").unwrap();

        assert!(is_empty_htoa_audio(&empty_htoa));
        assert!(!is_empty_htoa_audio(&big_htoa));
        assert!(!is_empty_htoa_audio(&track1));
        assert!(!is_empty_htoa_audio(&htoa_cue));

        let indexer = LocalIndexer::new(root.join("cache.json"));
        indexer.set_folders(&[root.to_string_lossy().into_owned()]);
        assert!(wait_until(3000, || {
            let st = indexer.status();
            !st.scanning && st.version > 0
        }));

        let files = indexer.all_files();
        assert_eq!(files.len(), 3);
        assert!(!files.iter().any(|f| f.path.ends_with("00. (HTOA).flac")));
        assert!(files
            .iter()
            .any(|f| f.path.ends_with("00. Hidden (HTOA).flac")));
        assert!(files.iter().any(|f| f.path.ends_with("01. Track.flac")));
        assert!(files.iter().any(|f| f.path.ends_with("Album (HTOA).cue")));

        indexer.shutdown();
        let _ = fs::remove_dir_all(&root);
    }
}
