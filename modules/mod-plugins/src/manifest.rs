use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_ALLOWED_BINS: usize = 8;
const MAX_SETTINGS_PER_PLUGIN: usize = 24;
const MAX_OPTIONS_PER_SETTING: usize = 12;

/// Явные права доступа (capabilities), запрашиваемые плагином в `plugin.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginPermission {
    /// Подписка на события `EventBus` (смена трека, play/pause, seek, комната).
    Events,
    /// Регистрация источника контента в `MediaProviderRegistry` (Омнибокс).
    MediaProvider,
    /// Безопасные команды управления плеером (открыть URI/URL, play/pause, тост).
    PlayerControl,
    /// Исходящие HTTP/HTTPS-запросы с таймаутом и лимитом ответа.
    Http,
    /// Изолированное key-value хранилище `storage.json` внутри папки плагина.
    Storage,
    /// Запуск разрешённых локальных утилит (без shell, только из белого списка).
    ExecLocal,
}

impl PluginPermission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::MediaProvider => "media_provider",
            Self::PlayerControl => "player_control",
            Self::Http => "http",
            Self::Storage => "storage",
            Self::ExecLocal => "exec_local",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Events => "EVENTS",
            Self::MediaProvider => "SEARCH",
            Self::PlayerControl => "PLAYER",
            Self::Http => "NET",
            Self::Storage => "STORE",
            Self::ExecLocal => "EXEC",
        }
    }
}

/// Тип декларативного поля настройки плагина в `[[settings]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSettingKind {
    /// Булевый тумблер Вкл/Выкл.
    Toggle,
    /// Текстовое поле (с опциональными быстрыми пресетами-кнопками в `options`).
    Text,
    /// Секретное поле (OAuth-токен, cookie, API-ключ): в UI скрыто, есть «Вставить» и «Очистить».
    Secret,
    /// Выбор одного значения из списка кнопок `options`.
    Select,
    /// Путь к папке на диске с нативным диалогом выбора папки.
    Path,
    /// Кнопка действия, вызывающая команду плагина (`opvs.commands.register`).
    Action,
}

impl PluginSettingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Text => "text",
            Self::Secret => "secret",
            Self::Select => "select",
            Self::Path => "path",
            Self::Action => "action",
        }
    }

    pub fn is_persisted(self) -> bool {
        !matches!(self, Self::Action)
    }
}

/// Вариант выбора (для `select`) или быстрый пресет (для `text`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettingOption {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub label_en: String,
}

impl PluginSettingOption {
    pub fn display_label(&self, is_en: bool) -> &str {
        if is_en && !self.label_en.is_empty() {
            &self.label_en
        } else {
            &self.label
        }
    }
}

/// Значение по умолчанию в `[[settings]]` (`true`, `"https://..."`, `80`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PluginSettingDefault {
    Bool(bool),
    String(String),
    Int(i64),
}

impl PluginSettingDefault {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_string(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::String(s) => s.clone(),
            Self::Int(n) => n.to_string(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Bool(b) => JsonValue::Bool(*b),
            Self::String(s) => JsonValue::String(s.clone()),
            Self::Int(n) => JsonValue::from(*n),
        }
    }
}

/// Декларативное описание одного элемента настроек плагина (`[[settings]]` в `plugin.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettingSpec {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: PluginSettingKind,
    pub label: String,
    #[serde(default)]
    pub label_en: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub description_en: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub placeholder_en: String,
    #[serde(default)]
    pub default: Option<PluginSettingDefault>,
    #[serde(default)]
    pub options: Vec<PluginSettingOption>,
    /// Имя зарегистрированной команды плагина (`opvs.commands.register`) для `type = "action"`.
    #[serde(default)]
    pub command: String,
    /// Опциональная команда плагина, вызываемая после изменения значения из UI.
    #[serde(default)]
    pub on_change: String,
    /// Опасное действие (подсветка красным при наведении для `type = "action"`).
    #[serde(default)]
    pub danger: bool,
}

impl PluginSettingSpec {
    pub fn display_label(&self, is_en: bool) -> &str {
        if is_en && !self.label_en.is_empty() {
            &self.label_en
        } else {
            &self.label
        }
    }

    pub fn display_description(&self, is_en: bool) -> &str {
        if is_en && !self.description_en.is_empty() {
            &self.description_en
        } else {
            &self.description
        }
    }

    pub fn display_placeholder(&self, is_en: bool) -> &str {
        if is_en && !self.placeholder_en.is_empty() {
            &self.placeholder_en
        } else {
            &self.placeholder
        }
    }

    pub fn default_bool(&self) -> bool {
        self.default
            .as_ref()
            .and_then(PluginSettingDefault::as_bool)
            .unwrap_or(false)
    }

    pub fn default_string(&self) -> String {
        match &self.default {
            Some(def) => def.as_string(),
            None if self.kind == PluginSettingKind::Select => self
                .options
                .first()
                .map(|o| o.value.clone())
                .unwrap_or_default(),
            None => String::new(),
        }
    }
}

fn default_version() -> String {
    "0.1.0".to_string()
}

fn default_entry() -> String {
    "init.lua".to_string()
}

/// Декларативный манифест плагина (`plugins/<id>/plugin.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub name_en: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub description_en: String,
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default)]
    pub permissions: Vec<PluginPermission>,
    #[serde(default)]
    pub allowed_bins: Vec<String>,
    #[serde(default)]
    pub settings: Vec<PluginSettingSpec>,
}

impl PluginManifest {
    pub fn display_name(&self, is_en: bool) -> &str {
        if is_en && !self.name_en.is_empty() {
            &self.name_en
        } else {
            &self.name
        }
    }

    pub fn display_description(&self, is_en: bool) -> &str {
        if is_en && !self.description_en.is_empty() {
            &self.description_en
        } else {
            &self.description
        }
    }

    pub fn find_setting(&self, key: &str) -> Option<&PluginSettingSpec> {
        let needle = key.trim();
        self.settings.iter().find(|s| s.key == needle)
    }
}

/// Проверенный манифест с привязкой к директории на диске.
#[derive(Debug, Clone)]
pub struct LoadedManifest {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub entry_path: PathBuf,
}

impl LoadedManifest {
    pub fn has_permission(&self, perm: PluginPermission) -> bool {
        self.manifest.permissions.contains(&perm)
    }

    pub fn is_bin_allowed(&self, bin_name: &str) -> bool {
        let needle = bin_name.trim();
        if needle.is_empty() {
            return false;
        }
        self.manifest
            .allowed_bins
            .iter()
            .any(|b| b.eq_ignore_ascii_case(needle))
    }
}

pub fn is_reserved_id(id: &str) -> bool {
    matches!(id, "local" | "web" | "all" | "system" | "opvs" | "builtin")
}

pub fn validate_plugin_id(raw: &str) -> Result<String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.len() < 2 || id.len() > 64 {
        bail!("plugin.id должен быть длиной от 2 до 64 символов");
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        bail!("plugin.id должен начинаться с латинской буквы или цифры");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        bail!("plugin.id допускает только [a-z0-9_-]");
    }
    if is_reserved_id(&id) {
        bail!("plugin.id '{id}' зарезервирован системой");
    }
    Ok(id)
}

fn validate_entry_rel_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        bail!("plugin.entry не задан или слишком длинный");
    }
    if trimmed.contains('\\') || trimmed.starts_with('/') {
        bail!("plugin.entry должен быть относительным POSIX-путём внутри папки плагина");
    }

    let rel = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("plugin.entry не может выходить за пределы папки плагина: '{trimmed}'");
            }
        }
    }

    let ext = clean
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    if !matches!(ext.as_deref(), Some("lua") | Some("luau")) {
        bail!("plugin.entry должен иметь расширение .lua или .luau");
    }

    Ok(clean)
}

fn validate_bin_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 || name == "." || name == ".." {
        bail!("некорректное имя бинарника в allowed_bins: '{raw}'");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        bail!("allowed_bins допускает только имя файла [a-zA-Z0-9._-] без путей: '{raw}'");
    }
    Ok(name.to_string())
}

fn validate_setting_key(raw: &str) -> Result<String> {
    let key = raw.trim();
    if key.is_empty() || key.len() > 64 {
        bail!("settings.key должен быть длиной от 1 до 64 символов");
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("settings.key допускает только [a-zA-Z0-9_.-]: '{raw}'");
    }
    Ok(key.to_string())
}

fn validate_command_name(raw: &str, field_name: &str) -> Result<String> {
    let cmd = raw.trim().to_ascii_lowercase();
    if cmd.is_empty()
        || cmd.len() > 64
        || !cmd.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
        })
    {
        bail!("{field_name} допускает только [a-z0-9_.-] (1..64): '{raw}'");
    }
    Ok(cmd)
}

fn trim_chars(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

fn validate_settings(
    raw_settings: Vec<PluginSettingSpec>,
    permissions: &[PluginPermission],
) -> Result<Vec<PluginSettingSpec>> {
    if raw_settings.len() > MAX_SETTINGS_PER_PLUGIN {
        bail!("[[settings]] не может содержать больше {MAX_SETTINGS_PER_PLUGIN} элементов");
    }

    let has_storage = permissions.contains(&PluginPermission::Storage);
    let mut seen_keys = HashSet::new();
    let mut clean_settings = Vec::with_capacity(raw_settings.len());

    for mut spec in raw_settings {
        spec.key = validate_setting_key(&spec.key)?;
        let key_low = spec.key.to_ascii_lowercase();
        if !seen_keys.insert(key_low) {
            bail!("дублирующийся settings.key: '{}'", spec.key);
        }

        if spec.kind.is_persisted() && !has_storage {
            bail!(
                "настройка '{}' (type={}) требует права 'storage' в permissions",
                spec.key,
                spec.kind.as_str()
            );
        }

        spec.label = trim_chars(&spec.label, 80);
        if spec.label.is_empty() {
            bail!("settings.label не может быть пустым для '{}'", spec.key);
        }
        spec.label_en = trim_chars(&spec.label_en, 80);
        spec.description = trim_chars(&spec.description, 240);
        spec.description_en = trim_chars(&spec.description_en, 240);
        spec.placeholder = trim_chars(&spec.placeholder, 120);
        spec.placeholder_en = trim_chars(&spec.placeholder_en, 120);

        if !spec.on_change.trim().is_empty() {
            spec.on_change = validate_command_name(&spec.on_change, "settings.on_change")?;
        } else {
            spec.on_change.clear();
        }

        if spec.options.len() > MAX_OPTIONS_PER_SETTING {
            bail!(
                "settings.options для '{}' не может превышать {MAX_OPTIONS_PER_SETTING} пунктов",
                spec.key
            );
        }
        let mut seen_opts = HashSet::new();
        let mut clean_opts = Vec::with_capacity(spec.options.len());
        for opt in spec.options {
            let val = trim_chars(&opt.value, 256);
            let lbl = trim_chars(&opt.label, 64);
            let lbl_en = trim_chars(&opt.label_en, 64);
            if val.is_empty() || lbl.is_empty() {
                bail!(
                    "пустое значение или подпись в settings.options для '{}'",
                    spec.key
                );
            }
            if seen_opts.insert(val.clone()) {
                clean_opts.push(PluginSettingOption {
                    value: val,
                    label: lbl,
                    label_en: lbl_en,
                });
            }
        }
        spec.options = clean_opts;

        match spec.kind {
            PluginSettingKind::Action => {
                if spec.command.trim().is_empty() {
                    bail!(
                        "для настройки '{}' (type='action') обязателен command",
                        spec.key
                    );
                }
                spec.command = validate_command_name(&spec.command, "settings.command")?;
                spec.default = None;
                spec.options.clear();
            }
            PluginSettingKind::Select => {
                spec.command.clear();
                spec.danger = false;
                if spec.options.is_empty() {
                    bail!(
                        "для настройки '{}' (type='select') нужен хотя бы один элемент в options",
                        spec.key
                    );
                }
                if let Some(def) = &spec.default {
                    let def_s = def.as_string();
                    if !spec.options.iter().any(|o| o.value == def_s) {
                        bail!(
                            "settings.default ('{def_s}') для '{}' отсутствует в options",
                            spec.key
                        );
                    }
                }
            }
            PluginSettingKind::Toggle => {
                spec.command.clear();
                spec.danger = false;
                spec.options.clear();
                if let Some(def) = &spec.default {
                    if def.as_bool().is_none() {
                        bail!(
                            "для настройки '{}' (type='toggle') default должен быть boolean",
                            spec.key
                        );
                    }
                }
            }
            PluginSettingKind::Text => {
                spec.command.clear();
                spec.danger = false;
                if let Some(PluginSettingDefault::Bool(_)) = &spec.default {
                    bail!(
                        "для настройки '{}' (type='text') default не может быть boolean",
                        spec.key
                    );
                }
            }
            PluginSettingKind::Secret | PluginSettingKind::Path => {
                spec.command.clear();
                spec.danger = false;
                spec.options.clear();
                if let Some(PluginSettingDefault::Bool(_)) = &spec.default {
                    bail!(
                        "для настройки '{}' (type='{}') default должен быть строкой",
                        spec.key,
                        spec.kind.as_str()
                    );
                }
            }
        }

        clean_settings.push(spec);
    }

    Ok(clean_settings)
}

/// Разбирает и валидирует текст `plugin.toml` без обращения к файловой системе.
pub fn parse_and_validate_toml(raw: &str) -> Result<PluginManifest> {
    let mut m: PluginManifest = toml::from_str(raw).context("ошибка разбора TOML в plugin.toml")?;

    m.id = validate_plugin_id(&m.id)?;
    m.name = trim_chars(&m.name, 64);
    if m.name.is_empty() {
        bail!("plugin.name не может быть пустым");
    }
    m.name_en = trim_chars(&m.name_en, 64);

    m.version = trim_chars(&m.version, 32);
    if m.version.is_empty() {
        m.version = default_version();
    }
    m.author = trim_chars(&m.author, 64);
    m.description = trim_chars(&m.description, 256);
    m.description_en = trim_chars(&m.description_en, 256);

    let clean_entry = validate_entry_rel_path(&m.entry)?;
    m.entry = clean_entry.to_string_lossy().replace('\\', "/");

    // Дедупликация прав с сохранением исходного порядка
    let mut seen_perms = HashSet::new();
    m.permissions.retain(|p| seen_perms.insert(*p));

    // Валидация allowed_bins
    if m.allowed_bins.len() > MAX_ALLOWED_BINS {
        bail!("allowed_bins не может содержать больше {MAX_ALLOWED_BINS} записей");
    }
    let mut clean_bins = Vec::with_capacity(m.allowed_bins.len());
    let mut seen_bins = HashSet::new();
    for raw_bin in &m.allowed_bins {
        let bin = validate_bin_name(raw_bin)?;
        let key = bin.to_ascii_lowercase();
        if seen_bins.insert(key) {
            clean_bins.push(bin);
        }
    }
    if !clean_bins.is_empty() && !m.permissions.contains(&PluginPermission::ExecLocal) {
        bail!("allowed_bins требует явного права 'exec_local' в permissions");
    }
    m.allowed_bins = clean_bins;

    // Валидация декларативных настроек [[settings]]
    m.settings = validate_settings(m.settings, &m.permissions)?;

    Ok(m)
}

/// Загружает `plugin.toml` из указанной директории плагина и проверяет файл точки входа.
pub fn load_manifest_from_dir(plugin_dir: &Path) -> Result<LoadedManifest> {
    let canon_dir = fs::canonicalize(plugin_dir).with_context(|| {
        format!(
            "не удалось открыть каталог плагина {}",
            plugin_dir.display()
        )
    })?;
    if !canon_dir.is_dir() {
        bail!(
            "путь плагина не является каталогом: {}",
            canon_dir.display()
        );
    }

    let manifest_path = canon_dir.join("plugin.toml");
    let meta = fs::metadata(&manifest_path)
        .with_context(|| format!("не найден файл {}", manifest_path.display()))?;
    if !meta.is_file() {
        bail!("plugin.toml должен быть обычным файлом");
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        bail!("plugin.toml превышает лимит {MAX_MANIFEST_BYTES} байт");
    }

    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("не удалось прочитать {}", manifest_path.display()))?;
    let manifest = parse_and_validate_toml(&raw)?;

    let candidate_entry = canon_dir.join(&manifest.entry);
    let canon_entry = fs::canonicalize(&candidate_entry)
        .with_context(|| format!("точка входа не найдена: {}", candidate_entry.display()))?;
    if !canon_entry.is_file() {
        bail!("точка входа не является файлом: {}", canon_entry.display());
    }
    if !canon_entry.starts_with(&canon_dir) {
        bail!("точка входа выходит за пределы каталога плагина (симлинк запрещён)");
    }

    Ok(LoadedManifest {
        manifest,
        dir: canon_dir,
        entry_path: canon_entry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_manifest_with_defaults_and_dedup() {
        let toml = r#"
id = "YT-Helper"
name = "YouTube Helper"
author = "OPVS"
description = "Demo plugin"
permissions = ["events", "http", "events", "media_provider"]
"#;
        let m = parse_and_validate_toml(toml).unwrap();
        assert_eq!(m.id, "yt-helper");
        assert_eq!(m.version, "0.1.0");
        assert_eq!(m.entry, "init.lua");
        assert_eq!(
            m.permissions,
            vec![
                PluginPermission::Events,
                PluginPermission::Http,
                PluginPermission::MediaProvider,
            ]
        );
    }

    #[test]
    fn rejects_reserved_and_malformed_ids() {
        for bad in ["local", "web", "a", "bad id", "-leading", "кириллица"] {
            assert!(validate_plugin_id(bad).is_err(), "expected err for {bad}");
        }
    }

    #[test]
    fn rejects_unsafe_entry_paths() {
        for bad in ["../evil.lua", "C:\\evil.lua", "/etc/passwd.lua", "init.txt"] {
            let toml = format!("id = \"ok-id\"\nname = \"Ok\"\nentry = \"{bad}\"\n");
            assert!(
                parse_and_validate_toml(&toml).is_err(),
                "expected err for {bad}"
            );
        }
    }

    #[test]
    fn validates_allowed_bins_and_requires_exec_local() {
        let without_perm = r#"
id = "dl-helper"
name = "DL"
allowed_bins = ["yt-dlp.exe"]
"#;
        assert!(parse_and_validate_toml(without_perm).is_err());

        let with_sep = r#"
id = "dl-helper"
name = "DL"
permissions = ["exec_local"]
allowed_bins = ["../yt-dlp.exe"]
"#;
        assert!(parse_and_validate_toml(with_sep).is_err());

        let valid = r#"
id = "dl-helper"
name = "DL"
permissions = ["exec_local"]
allowed_bins = ["yt-dlp.exe", "YT-DLP.EXE"]
"#;
        let m = parse_and_validate_toml(valid).unwrap();
        assert_eq!(m.allowed_bins, vec!["yt-dlp.exe"]);
    }

    #[test]
    fn validates_declarative_settings_schema() {
        let toml = r#"
id = "shiki-cfg"
name = "Shiki"
permissions = ["storage", "http"]

[[settings]]
key = "api_base"
type = "text"
label = "Основной домен"
label_en = "Primary Domain"
default = "https://shikimori.io"
on_change = "apply_network"
options = [
    { value = "https://shikimori.io", label = "shikimori.io" },
    { value = "https://shiki.one", label = "shiki.one" },
]

[[settings]]
key = "auto_bind"
type = "toggle"
label = "Автопривязка"
default = true

[[settings]]
key = "watch_threshold"
type = "select"
label = "Порог"
default = "80"
options = [
    { value = "70", label = "70%" },
    { value = "80", label = "80%" },
]

[[settings]]
key = "oauth_token"
type = "secret"
label = "OAuth-токен"

[[settings]]
key = "test_btn"
type = "action"
label = "Проверить"
command = "test_connection"
danger = true
"#;
        let m = parse_and_validate_toml(toml).unwrap();
        assert_eq!(m.settings.len(), 5);
        assert_eq!(m.settings[0].display_label(true), "Primary Domain");
        assert_eq!(m.settings[0].options.len(), 2);
        assert_eq!(m.settings[0].on_change, "apply_network");
        assert!(m.settings[1].default_bool());
        assert_eq!(m.settings[2].default_string(), "80");
        assert_eq!(m.settings[4].command, "test_connection");
        assert!(m.settings[4].danger);
    }

    #[test]
    fn rejects_invalid_settings_without_storage_or_bad_defaults() {
        // Persisted setting без права storage
        let no_storage = r#"
id = "no-store"
name = "NoStore"
[[settings]]
key = "host"
type = "text"
label = "Host"
"#;
        assert!(parse_and_validate_toml(no_storage).is_err());

        // Action без storage разрешён, но требует command
        let action_no_cmd = r#"
id = "act-bad"
name = "ActBad"
[[settings]]
key = "ping"
type = "action"
label = "Ping"
"#;
        assert!(parse_and_validate_toml(action_no_cmd).is_err());

        let action_ok = r#"
id = "act-ok"
name = "ActOk"
[[settings]]
key = "ping"
type = "action"
label = "Ping"
command = "run_ping"
"#;
        assert!(parse_and_validate_toml(action_ok).is_ok());

        // Select с дефолтом вне options
        let bad_select = r#"
id = "sel-bad"
name = "SelBad"
permissions = ["storage"]
[[settings]]
key = "mode"
type = "select"
label = "Mode"
default = "999"
options = [{ value = "80", label = "80%" }]
"#;
        assert!(parse_and_validate_toml(bad_select).is_err());
    }

    #[test]
    fn loads_from_directory_and_checks_entry_presence() {
        let tmp = std::env::temp_dir().join(format!("opvs_manifest_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        fs::write(
            tmp.join("plugin.toml"),
            "id = \"demo-mod\"\nname = \"Demo\"\nentry = \"main.luau\"\n",
        )
        .unwrap();
        // Без файла точки входа загрузка должна падать
        assert!(load_manifest_from_dir(&tmp).is_err());

        fs::write(tmp.join("main.luau"), "return {}").unwrap();
        let loaded = load_manifest_from_dir(&tmp).unwrap();
        assert_eq!(loaded.manifest.id, "demo-mod");
        assert!(loaded.entry_path.ends_with("main.luau"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn localized_fields_fall_back_cleanly() {
        let toml = r#"
id = "loc-demo"
name = "Плагин"
name_en = "Plugin"
description = "Описание"
description_en = "Description"
"#;
        let m = parse_and_validate_toml(toml).unwrap();
        assert_eq!(m.display_name(false), "Плагин");
        assert_eq!(m.display_name(true), "Plugin");
        assert_eq!(m.display_description(false), "Описание");
        assert_eq!(m.display_description(true), "Description");

        let fallback = parse_and_validate_toml("id = \"loc-fb\"\nname = \"Только RU\"\n").unwrap();
        assert_eq!(fallback.display_name(true), "Только RU");
        assert_eq!(fallback.display_description(true), "");
    }
}
