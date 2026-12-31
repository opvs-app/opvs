pub mod folder_tree;
pub mod indexer;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use opvs_core::{EventBus, ModuleMeta, OpvsModule};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub use folder_tree::{path_is_in_folder, FolderTreeNode};
pub use indexer::{IndexStatus, IndexedFile, LocalIndexer};

const MAX_HISTORY_ITEMS: usize = 30;
const MAX_PLAYLIST_NAME_CHARS: usize = 48;

/// Идентификатор временного («Текущего») плейлиста.
pub const TEMP_PLAYLIST_ID: &str = "";

/// Минимальная позиция воспроизведения (10 мин), начиная с которой запоминается resume.
/// Всё, что просмотрено или прослушано меньше 10 минут (включая короткие треки), стартует с `00:00`.
pub const RESUME_MIN_POSITION_SEC: f64 = 600.0;

/// Возвращает `true`, если позицию нужно сохранить и восстановить:
/// `position >= 10 мин` и не в последних 10 секундах файла.
pub fn should_remember_resume(position: f64, duration: f64) -> bool {
    position.is_finite()
        && position >= RESUME_MIN_POSITION_SEC
        && (duration <= 0.0 || (duration.is_finite() && position < duration - 10.0))
}

/// Возвращает `(group_key, display_name)` для родительской папки медиафайла.
pub fn folder_group_info(path_str: &str) -> (String, String) {
    let clean = indexer::clean_path_string(Path::new(path_str));
    let p = Path::new(&clean);
    let Some(parent) = p.parent() else {
        return (String::new(), String::new());
    };
    let parent_str = parent.to_string_lossy().into_owned();
    if parent_str.is_empty() {
        return (String::new(), String::new());
    }
    let key = indexer::path_key(&parent_str);
    let name = parent
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or(parent_str);
    (key, name)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LibraryEntry {
    pub path: String,
    pub title: String,
    pub last_position: f64,
    pub duration: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedPlaylist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub items: Vec<LibraryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub id: String,
    pub name: String,
    pub count: usize,
    pub is_temp: bool,
    pub active: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LibraryData {
    #[serde(default)]
    queue: Vec<LibraryEntry>,
    #[serde(default)]
    queue_title: String,
    #[serde(default)]
    playlists: Vec<SavedPlaylist>,
    #[serde(default)]
    active_playlist_id: String,
    #[serde(default)]
    history: Vec<LibraryEntry>,
}

struct LibraryInner {
    active: bool,
    storage_path: PathBuf,
    data: LibraryData,
    configured_folders: Vec<String>,
    collapsed_groups: HashSet<(String, String)>,
    playlist_seq: u64,
}

#[derive(Clone)]
pub struct LibraryStore {
    inner: Arc<Mutex<LibraryInner>>,
    indexer: LocalIndexer,
}

impl LibraryStore {
    pub fn new(storage_path: PathBuf) -> Self {
        let cache_path = storage_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("opvs_index_cache.json"))
            .unwrap_or_else(|| PathBuf::from("opvs_index_cache.json"));

        Self {
            inner: Arc::new(Mutex::new(LibraryInner {
                active: false,
                storage_path,
                data: LibraryData::default(),
                configured_folders: Vec::new(),
                collapsed_groups: HashSet::new(),
                playlist_seq: 0,
            })),
            indexer: LocalIndexer::new(cache_path),
        }
    }

    pub fn indexer(&self) -> &LocalIndexer {
        &self.indexer
    }

    pub fn indexed_folders(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .configured_folders
            .clone()
    }

    pub fn set_indexed_folders(&self, folders: &[String]) {
        let active = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.configured_folders = folders.to_vec();
            inner.active
        };
        if active {
            self.indexer.set_folders(folders);
        }
    }

    pub fn rescan_index(&self) {
        let (active, folders) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (inner.active, inner.configured_folders.clone())
        };
        if active {
            self.indexer.set_folders(&folders);
        }
    }

    pub fn shutdown_indexer(&self) {
        self.indexer.shutdown();
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    pub fn activate(&self) -> Result<()> {
        let folders = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.storage_path.exists() {
                match fs::read_to_string(&inner.storage_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<LibraryData>(&raw).ok())
                {
                    Some(mut data) => {
                        if !data.active_playlist_id.is_empty()
                            && !data
                                .playlists
                                .iter()
                                .any(|p| p.id == data.active_playlist_id)
                        {
                            data.active_playlist_id.clear();
                        }
                        inner.playlist_seq = data.playlists.len() as u64;
                        info!(
                            queue = data.queue.len(),
                            playlists = data.playlists.len(),
                            history = data.history.len(),
                            "mod-library: loaded database from {}",
                            inner.storage_path.display()
                        );
                        inner.data = data;
                    }
                    None => {
                        warn!("mod-library: failed to parse JSON, starting with empty database");
                        inner.data = LibraryData::default();
                        inner.playlist_seq = 0;
                    }
                }
            }
            inner.collapsed_groups.clear();
            inner.active = true;
            inner.configured_folders.clone()
        };
        if !folders.is_empty() {
            self.indexer.set_folders(&folders);
        }
        Ok(())
    }

    pub fn deactivate(&self) -> Result<()> {
        self.indexer.shutdown();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active {
            Self::save_locked(&inner);
            inner.data.queue.clear();
            inner.data.queue_title.clear();
            inner.data.playlists.clear();
            inner.data.active_playlist_id.clear();
            inner.data.history.clear();
            inner.collapsed_groups.clear();
            inner.active = false;
        }
        Ok(())
    }

    fn save_locked(inner: &LibraryInner) {
        if let Ok(json) = serde_json::to_string_pretty(&inner.data) {
            if let Some(parent) = inner.storage_path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(parent);
                }
            }
            let tmp = inner.storage_path.with_extension("json.tmp");
            if fs::write(&tmp, &json).is_ok() {
                if fs::rename(&tmp, &inner.storage_path).is_err() {
                    let _ = fs::write(&inner.storage_path, json);
                    let _ = fs::remove_file(&tmp);
                }
            } else if let Err(err) = fs::write(&inner.storage_path, json) {
                warn!(
                    "mod-library: failed to save {}: {err}",
                    inner.storage_path.display()
                );
            }
        }
    }

    fn entry_title(path: &Path) -> String {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }

    fn sanitize_playlist_name(raw: &str) -> Option<String> {
        let name: String = raw.trim().chars().take(MAX_PLAYLIST_NAME_CHARS).collect();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }

    fn next_playlist_id(inner: &mut LibraryInner) -> String {
        inner.playlist_seq = inner.playlist_seq.wrapping_add(1);
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("pl-{ms:x}-{}", inner.playlist_seq)
    }

    fn active_entries_ref(data: &LibraryData) -> &[LibraryEntry] {
        if !data.active_playlist_id.is_empty() {
            if let Some(pl) = data
                .playlists
                .iter()
                .find(|p| p.id == data.active_playlist_id)
            {
                return &pl.items;
            }
        }
        &data.queue
    }

    fn active_entries_mut(data: &mut LibraryData) -> &mut Vec<LibraryEntry> {
        if !data.active_playlist_id.is_empty() {
            let active_id = data.active_playlist_id.clone();
            if let Some(pos) = data.playlists.iter().position(|p| p.id == active_id) {
                return &mut data.playlists[pos].items;
            }
            data.active_playlist_id.clear();
        }
        &mut data.queue
    }

    fn normalized_active_id(data: &LibraryData) -> String {
        if !data.active_playlist_id.is_empty()
            && data
                .playlists
                .iter()
                .any(|p| p.id == data.active_playlist_id)
        {
            data.active_playlist_id.clone()
        } else {
            TEMP_PLAYLIST_ID.to_string()
        }
    }

    fn insert_grouped(entries: &mut Vec<LibraryEntry>, entry: LibraryEntry) {
        let (gkey, _) = folder_group_info(&entry.path);
        if !gkey.is_empty() {
            if let Some(last_pos) = entries
                .iter()
                .rposition(|e| folder_group_info(&e.path).0 == gkey)
            {
                entries.insert(last_pos + 1, entry);
                return;
            }
        }
        entries.push(entry);
    }

    /// Возвращает `true`, если сейчас открыт временный («Текущий») плейлист.
    pub fn is_active_playlist_temp(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::normalized_active_id(&inner.data).is_empty()
    }

    /// Идентификатор активного плейлиста (`""` для временного).
    pub fn active_playlist_id(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::normalized_active_id(&inner.data)
    }

    /// Название активного сохранённого плейлиста (`None`, если активен «Текущий»).
    pub fn active_playlist_name(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.data.active_playlist_id.is_empty() {
            return None;
        }
        inner
            .data
            .playlists
            .iter()
            .find(|p| p.id == inner.data.active_playlist_id)
            .map(|p| p.name.clone())
    }

    pub fn temp_playlist_title(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .data
            .queue_title
            .clone()
    }

    pub fn set_temp_playlist_title(&self, title: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        let next = title.trim().to_string();
        if inner.data.queue_title != next {
            inner.data.queue_title = next;
            Self::save_locked(&inner);
        }
    }

    /// Список вкладок плейлистов: всегда начинается с временного (`temp_label`),
    /// далее — все сохранённые пользовательские плейлисты.
    pub fn playlist_summaries(&self, temp_label: &str) -> Vec<PlaylistSummary> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_id = Self::normalized_active_id(&inner.data);
        let mut out = Vec::with_capacity(inner.data.playlists.len() + 1);
        out.push(PlaylistSummary {
            id: TEMP_PLAYLIST_ID.to_string(),
            name: temp_label.to_string(),
            count: inner.data.queue.len(),
            is_temp: true,
            active: active_id.is_empty(),
        });
        for pl in &inner.data.playlists {
            out.push(PlaylistSummary {
                id: pl.id.clone(),
                name: pl.name.clone(),
                count: pl.items.len(),
                is_temp: false,
                active: active_id == pl.id,
            });
        }
        out
    }

    /// Авто-очистка временного («Текущего») плейлиста: переключает активный вид на «Текущий»,
    /// очищает его и наполняет `paths`, не затрагивая сохранённые плейлисты.
    pub fn replace_temp_playlist(&self, paths: &[PathBuf], title: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        inner.data.active_playlist_id.clear();
        inner.data.queue.clear();
        inner.data.queue_title = title.trim().to_string();
        inner.collapsed_groups.retain(|(pid, _)| !pid.is_empty());

        let mut seen = HashSet::new();
        for path in paths {
            let clean = indexer::clean_path_string(path);
            let key = indexer::path_key(&clean);
            if !seen.insert(key) {
                continue;
            }
            inner.data.queue.push(LibraryEntry {
                path: clean,
                title: Self::entry_title(path),
                last_position: 0.0,
                duration: 0.0,
            });
        }
        Self::save_locked(&inner);
    }

    /// Переключает активный плейлист (`""` / `"temp"` -> временный, иначе ID сохранённого).
    pub fn switch_playlist(&self, id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return false;
        }
        let target = id.trim();
        let next = if target.is_empty() || target.eq_ignore_ascii_case("temp") {
            String::new()
        } else if inner.data.playlists.iter().any(|p| p.id == target) {
            target.to_string()
        } else {
            return false;
        };
        if inner.data.active_playlist_id != next {
            inner.data.active_playlist_id = next;
            Self::save_locked(&inner);
        }
        true
    }

    /// Создаёт новый сохранённый плейлист (пустой либо копию «Текущего») и делает его активным.
    pub fn create_playlist(&self, name: &str, copy_from_temp: bool) -> Option<String> {
        let clean_name = Self::sanitize_playlist_name(name)?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return None;
        }
        let id = Self::next_playlist_id(&mut inner);
        let items = if copy_from_temp {
            inner.data.queue.clone()
        } else {
            Vec::new()
        };
        inner.data.playlists.push(SavedPlaylist {
            id: id.clone(),
            name: clean_name,
            items,
        });
        inner.data.active_playlist_id = id.clone();
        Self::save_locked(&inner);
        Some(id)
    }

    pub fn rename_playlist(&self, id: &str, new_name: &str) -> bool {
        let Some(clean_name) = Self::sanitize_playlist_name(new_name) else {
            return false;
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active || id.is_empty() {
            return false;
        }
        let Some(pl) = inner.data.playlists.iter_mut().find(|p| p.id == id) else {
            return false;
        };
        if pl.name != clean_name {
            pl.name = clean_name;
            Self::save_locked(&inner);
        }
        true
    }

    pub fn delete_playlist(&self, id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active || id.is_empty() {
            return false;
        }
        let Some(pos) = inner.data.playlists.iter().position(|p| p.id == id) else {
            return false;
        };
        inner.data.playlists.remove(pos);
        inner.collapsed_groups.retain(|(pid, _)| pid != id);
        if inner.data.active_playlist_id == id {
            inner.data.active_playlist_id.clear();
        }
        Self::save_locked(&inner);
        true
    }

    /// Удаляет все треки, принадлежащие указанной папке `folder_key`, из активного плейлиста.
    pub fn remove_folder_from_active(&self, folder_key: &str) -> usize {
        if folder_key.is_empty() {
            return 0;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return 0;
        }
        let active_id = Self::normalized_active_id(&inner.data);
        let removed = {
            let entries = Self::active_entries_mut(&mut inner.data);
            let before = entries.len();
            entries.retain(|e| folder_group_info(&e.path).0 != folder_key);
            before - entries.len()
        };
        if removed > 0 {
            inner
                .collapsed_groups
                .remove(&(active_id.clone(), folder_key.to_string()));
            if active_id.is_empty() && inner.data.queue.is_empty() {
                inner.data.queue_title.clear();
            }
            Self::save_locked(&inner);
        }
        removed
    }

    pub fn is_group_collapsed(&self, folder_key: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_id = Self::normalized_active_id(&inner.data);
        inner
            .collapsed_groups
            .contains(&(active_id, folder_key.to_string()))
    }

    pub fn toggle_group_collapsed(&self, folder_key: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_id = Self::normalized_active_id(&inner.data);
        let k = (active_id, folder_key.to_string());
        if inner.collapsed_groups.remove(&k) {
            false
        } else {
            inner.collapsed_groups.insert(k);
            true
        }
    }

    pub fn set_all_groups_collapsed(&self, collapsed: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_id = Self::normalized_active_id(&inner.data);
        if !collapsed {
            inner.collapsed_groups.retain(|(pid, _)| pid != &active_id);
            return;
        }
        let keys: HashSet<String> = Self::active_entries_ref(&inner.data)
            .iter()
            .map(|e| folder_group_info(&e.path).0)
            .filter(|k| !k.is_empty())
            .collect();
        for fk in keys {
            inner.collapsed_groups.insert((active_id.clone(), fk));
        }
    }

    /// Записывает открытие файла в историю и возвращает сохранённую позицию для продолжения
    /// (только для видео и длинного аудио > 10 мин; короткие треки всегда стартуют с `00:00`).
    pub fn record_opened(&self, path: &Path) -> Option<f64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return None;
        }
        let path_str = indexer::clean_path_string(path);
        let key = indexer::path_key(&path_str);
        let title = Self::entry_title(path);

        let mut prev_pos = 0.0;
        let mut prev_dur = 0.0;
        if let Some(idx) = inner
            .data
            .history
            .iter()
            .position(|e| indexer::path_key(&e.path) == key)
        {
            let old = inner.data.history.remove(idx);
            prev_pos = old.last_position;
            prev_dur = old.duration;
        }

        let allow_resume = should_remember_resume(prev_pos, prev_dur);
        if !allow_resume {
            prev_pos = 0.0;
        }

        inner.data.history.insert(
            0,
            LibraryEntry {
                path: path_str,
                title,
                last_position: prev_pos,
                duration: prev_dur,
            },
        );
        inner.data.history.truncate(MAX_HISTORY_ITEMS);
        Self::save_locked(&inner);

        if allow_resume {
            Some(prev_pos)
        } else {
            None
        }
    }

    pub fn update_progress(&self, path: &str, position: f64, duration: f64) {
        self.update_progress_inner(path, position, duration, 1.5);
    }

    /// Немедленно сохраняет позицию (при ручном seek, `■ Stop` и переключении файла).
    pub fn save_progress_now(&self, path: &str, position: f64, duration: f64) {
        self.update_progress_inner(path, position, duration, 0.2);
    }

    fn update_progress_inner(&self, path: &str, position: f64, duration: f64, min_delta: f64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active
            || path.is_empty()
            || !duration.is_finite()
            || duration <= 0.0
            || !position.is_finite()
        {
            return;
        }
        let key = indexer::path_key(path);
        let clamped = position.clamp(0.0, duration);
        let effective_pos = if should_remember_resume(clamped, duration) {
            clamped
        } else {
            0.0
        };

        let mut changed = false;
        for entry in &mut inner.data.history {
            if indexer::path_key(&entry.path) == key
                && ((entry.last_position - effective_pos).abs() >= min_delta
                    || (entry.duration - duration).abs() >= 1.0
                    || (effective_pos == 0.0 && entry.last_position != 0.0))
            {
                entry.last_position = effective_pos;
                entry.duration = duration;
                changed = true;
            }
        }
        for entry in &mut inner.data.queue {
            if indexer::path_key(&entry.path) == key {
                entry.last_position = effective_pos;
                entry.duration = duration;
            }
        }
        for pl in &mut inner.data.playlists {
            for entry in &mut pl.items {
                if indexer::path_key(&entry.path) == key {
                    entry.last_position = effective_pos;
                    entry.duration = duration;
                }
            }
        }
        if changed {
            Self::save_locked(&inner);
        }
    }

    /// Добавляет файлы в активный плейлист, автоматически группируя треки из одной папки.
    pub fn add_to_queue(&self, paths: &[PathBuf]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        let mut changed = false;
        let entries = Self::active_entries_mut(&mut inner.data);
        let mut existing_keys: HashSet<String> =
            entries.iter().map(|e| indexer::path_key(&e.path)).collect();
        for path in paths {
            let clean = indexer::clean_path_string(path);
            let key = indexer::path_key(&clean);
            if !existing_keys.insert(key) {
                continue;
            }
            Self::insert_grouped(
                entries,
                LibraryEntry {
                    path: clean,
                    title: Self::entry_title(path),
                    last_position: 0.0,
                    duration: 0.0,
                },
            );
            changed = true;
        }
        if changed {
            Self::save_locked(&inner);
        }
    }

    pub fn remove_from_queue(&self, index: usize) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        let active_id = Self::normalized_active_id(&inner.data);
        let removed = {
            let entries = Self::active_entries_mut(&mut inner.data);
            if index >= entries.len() {
                return;
            }
            entries.remove(index);
            true
        };
        if removed {
            if active_id.is_empty() && inner.data.queue.is_empty() {
                inner.data.queue_title.clear();
            }
            Self::save_locked(&inner);
        }
    }

    /// Ставит файл сразу после текущего трека (или в начало списка, если текущий не в плейлисте).
    pub fn insert_play_next(&self, current_path: &str, path: &Path) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        let path_str = indexer::clean_path_string(path);
        let target_key = indexer::path_key(&path_str);
        let cur_key = if current_path.is_empty() {
            String::new()
        } else {
            indexer::path_key(current_path)
        };

        let entries = Self::active_entries_mut(&mut inner.data);
        if !cur_key.is_empty()
            && cur_key == target_key
            && entries
                .iter()
                .any(|e| indexer::path_key(&e.path) == target_key)
        {
            return;
        }

        let entry = if let Some(existing_idx) = entries
            .iter()
            .position(|e| indexer::path_key(&e.path) == target_key)
        {
            entries.remove(existing_idx)
        } else {
            LibraryEntry {
                path: path_str,
                title: Self::entry_title(path),
                last_position: 0.0,
                duration: 0.0,
            }
        };

        let insert_at = if !cur_key.is_empty() {
            entries
                .iter()
                .position(|e| indexer::path_key(&e.path) == cur_key)
                .map(|idx| (idx + 1).min(entries.len()))
                .unwrap_or(0)
        } else {
            0
        };

        entries.insert(insert_at, entry);
        Self::save_locked(&inner);
    }

    pub fn clear_queue(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        let active_id = Self::normalized_active_id(&inner.data);
        Self::active_entries_mut(&mut inner.data).clear();
        inner.collapsed_groups.retain(|(pid, _)| pid != &active_id);
        if active_id.is_empty() {
            inner.data.queue_title.clear();
        }
        Self::save_locked(&inner);
    }

    pub fn clear_history(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.active {
            return;
        }
        inner.data.history.clear();
        Self::save_locked(&inner);
    }

    pub fn next_in_queue(&self, current_path: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entries = Self::active_entries_ref(&inner.data);
        if !inner.active || entries.is_empty() {
            return None;
        }
        let cur_key = indexer::path_key(current_path);
        if let Some(pos) = entries
            .iter()
            .position(|e| indexer::path_key(&e.path) == cur_key)
        {
            entries.get(pos + 1).map(|e| e.path.clone())
        } else {
            entries.first().map(|e| e.path.clone())
        }
    }

    /// Возвращает `(active, active_playlist_entries, history)`.
    pub fn snapshot(&self) -> (bool, Vec<LibraryEntry>, Vec<LibraryEntry>) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.active,
            Self::active_entries_ref(&inner.data).to_vec(),
            inner.data.history.clone(),
        )
    }
}

pub struct LibraryModule {
    store: LibraryStore,
    running: bool,
}

impl LibraryModule {
    pub fn new(store: LibraryStore) -> Self {
        Self {
            store,
            running: false,
        }
    }
}

impl OpvsModule for LibraryModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta {
            id: "mod-library",
            name: "Библиотека и очередь",
            description: "Локальный индексер, история просмотров и плейлист",
        }
    }

    fn start(&mut self, _bus: &EventBus) -> Result<()> {
        self.store.activate()?;
        self.running = true;
        info!("mod-library: started");
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.store.deactivate()?;
        self.running = false;
        info!("mod-library: stopped, resources released");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_storage(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "opvs_lib_{tag}_{}_{}.json",
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn smart_resume_requires_at_least_10_minutes_position() {
        assert!(!should_remember_resume(0.0, 1440.0));
        assert!(!should_remember_resume(420.0, 1440.0));
        assert!(!should_remember_resume(599.9, 1440.0));
        assert!(should_remember_resume(600.0, 1440.0));
        assert!(should_remember_resume(900.0, 3600.0));
        // Последние 10 секунд не резюмим (файл досмотрен)
        assert!(!should_remember_resume(1432.0, 1440.0));
        assert!(!should_remember_resume(600.0, 605.0));
    }

    #[test]
    fn library_store_resumes_only_past_10_min_and_resets_below_threshold() {
        let storage = temp_storage("resume");
        let store = LibraryStore::new(storage.clone());
        store.activate().unwrap();

        let song = Path::new("sample_track.flac");
        let episode = Path::new("episode_01.mkv");

        // Короткий трек — всегда с 00:00
        assert_eq!(store.record_opened(song), None);
        store.save_progress_now("sample_track.flac", 125.0, 480.0);
        assert_eq!(store.record_opened(song), None);

        // Видео до 10 мин — не запоминается
        assert_eq!(store.record_opened(episode), None);
        store.save_progress_now("episode_01.mkv", 420.0, 1440.0);
        assert_eq!(store.record_opened(episode), None);

        // Видео >= 10 мин — запоминается и восстанавливается
        store.save_progress_now("episode_01.mkv", 720.0, 1440.0);
        assert_eq!(store.record_opened(episode), Some(720.0));

        // Явный стоп / сброс в 00:00 стирает resume
        store.save_progress_now("episode_01.mkv", 0.0, 1440.0);
        assert_eq!(store.record_opened(episode), None);

        let _ = fs::remove_file(&storage);
    }

    #[test]
    fn insert_play_next_places_after_current_and_moves_existing_entry() {
        let storage = temp_storage("play_next");
        let store = LibraryStore::new(storage.clone());
        store.activate().unwrap();

        let a = PathBuf::from(r"D:\Music\a.flac");
        let b = PathBuf::from(r"D:\Music\b.flac");
        let c = PathBuf::from(r"D:\Music\c.flac");
        let d = PathBuf::from(r"D:\Music\d.flac");
        store.add_to_queue(&[a.clone(), b.clone(), c.clone()]);
        store.save_progress_now(r"D:\Music\c.flac", 650.0, 1800.0);

        // Существующий C переставляется сразу после A с сохранением прогресса
        store.insert_play_next(r"d:/music/a.flac", &c);
        let (_, q, _) = store.snapshot();
        assert_eq!(
            q.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            vec!["a.flac", "c.flac", "b.flac"]
        );
        assert_eq!(q[1].last_position, 650.0);

        // Новый D при текущем B падает в хвост после B
        store.insert_play_next(r"D:\Music\b.flac", &d);
        let (_, q, _) = store.snapshot();
        assert_eq!(
            q.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            vec!["a.flac", "c.flac", "b.flac", "d.flac"]
        );

        // Текущий трек не дублируется и не сдвигается
        store.insert_play_next(r"D:\Music\c.flac", &c);
        let (_, q, _) = store.snapshot();
        assert_eq!(q.len(), 4);
        assert_eq!(q[1].title, "c.flac");

        // Если текущий трек вне плейлиста — вставка в начало
        store.insert_play_next(r"E:\Other\x.mkv", &d);
        let (_, q, _) = store.snapshot();
        assert_eq!(q[0].title, "d.flac");

        let _ = fs::remove_file(&storage);
    }

    #[test]
    fn saved_playlists_protect_from_temp_replace_and_group_by_folder() {
        let storage = temp_storage("playlists");
        // Имитация старого opvs_library.json без новых полей playlists/active_playlist_id
        fs::write(
            &storage,
            r#"{"queue":[{"path":"D:\\A\\1.mp3","title":"1.mp3","last_position":0.0,"duration":0.0}],"history":[]}"#,
        )
        .unwrap();

        let store = LibraryStore::new(storage.clone());
        store.activate().unwrap();
        assert!(store.is_active_playlist_temp());
        assert_eq!(store.snapshot().1.len(), 1);

        // Добавляем вторую папку и затем ещё трек из первой — группируется рядом с A
        store.add_to_queue(&[PathBuf::from(r"D:\B\10.mp3"), PathBuf::from(r"D:\A\2.mp3")]);
        let (_, q, _) = store.snapshot();
        assert_eq!(
            q.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            vec!["1.mp3", "2.mp3", "10.mp3"]
        );

        // Сохраняем копию текущего как постоянный плейлист
        let rock_id = store.create_playlist("  Metal Base  ", true).unwrap();
        assert!(!store.is_active_playlist_temp());
        assert_eq!(store.active_playlist_name().as_deref(), Some("Metal Base"));

        // Открытие внешнего файла авто-очищает «Текущий», но НЕ трогает сохранённый плейлист
        store.replace_temp_playlist(&[PathBuf::from(r"E:\Film\movie.mkv")], "");
        assert!(store.is_active_playlist_temp());
        assert_eq!(store.snapshot().1.len(), 1);
        assert_eq!(store.snapshot().1[0].title, "movie.mkv");

        assert!(store.switch_playlist(&rock_id));
        assert_eq!(store.snapshot().1.len(), 3);

        // Сворачивание и удаление целой папки из плейлиста
        let (a_key, a_name) = folder_group_info(r"D:\A\1.mp3");
        assert_eq!(a_name, "A");
        assert!(!store.is_group_collapsed(&a_key));
        assert!(store.toggle_group_collapsed(&a_key));
        assert!(store.is_group_collapsed(&a_key));

        let removed = store.remove_folder_from_active(&a_key);
        assert_eq!(removed, 2);
        assert!(!store.is_group_collapsed(&a_key));
        assert_eq!(store.snapshot().1.len(), 1);
        assert_eq!(store.snapshot().1[0].title, "10.mp3");

        // Переименование и персистентность после перезапуска
        assert!(store.rename_playlist(&rock_id, "Heavy"));
        store.deactivate().unwrap();

        let store2 = LibraryStore::new(storage.clone());
        store2.activate().unwrap();
        let summaries = store2.playlist_summaries("Текущий");
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].name, "Текущий");
        assert_eq!(summaries[0].count, 1);
        assert_eq!(summaries[1].name, "Heavy");
        assert_eq!(summaries[1].count, 1);
        assert!(summaries[1].active);

        assert!(store2.delete_playlist(&rock_id));
        assert!(store2.is_active_playlist_temp());
        assert_eq!(store2.playlist_summaries("Текущий").len(), 1);

        let _ = fs::remove_file(&storage);
    }
}
