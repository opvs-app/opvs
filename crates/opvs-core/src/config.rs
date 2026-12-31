use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::keymap::Keymap;

pub const TURN_SECRET_MASK: &str = "••••••••••••";
pub const DEFAULT_FLOATING_OPACITY_PCT: f32 = 94.0;
pub const MIN_SIDEBAR_LOGICAL_W: f32 = 140.0;
pub const MIN_DRAWER_LOGICAL_W: f32 = 240.0;
const MAX_LAYOUT_LOGICAL_W: f32 = 7680.0;

pub const DEFAULT_ADBLOCK_UPDATE_INTERVAL_HOURS: u32 = 24;
pub const MIN_ADBLOCK_UPDATE_INTERVAL_HOURS: u32 = 6;
pub const MAX_ADBLOCK_UPDATE_INTERVAL_HOURS: u32 = 720;
pub const APP_AUTO_CHECK_INTERVAL_SECS: u64 = 12 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnMode {
    #[default]
    Default,
    ExpressTurn,
    Cloudflare,
    Custom,
}

impl TurnMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::ExpressTurn => "expressturn",
            Self::Cloudflare => "cloudflare",
            Self::Custom => "custom",
        }
    }

    pub fn from_str_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "expressturn" => Some(Self::ExpressTurn),
            "cloudflare" => Some(Self::Cloudflare),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::ExpressTurn,
            2 => Self::Cloudflare,
            3 => Self::Custom,
            _ => Self::Default,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::Default => 0,
            Self::ExpressTurn => 1,
            Self::Cloudflare => 2,
            Self::Custom => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnSettings {
    pub mode: TurnMode,
    pub expressturn_user: String,
    pub expressturn_pass: String,
    pub cloudflare_token_id: String,
    pub cloudflare_api_token: String,
    pub custom_json: String,
}

fn trim_limit(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

impl TurnSettings {
    /// Возвращает копию настроек с замаскированными секретами для отображения в UI.
    pub fn masked(&self) -> Self {
        let mut out = self.clone();
        if !out.expressturn_pass.is_empty() {
            out.expressturn_pass = TURN_SECRET_MASK.to_string();
        }
        if !out.cloudflare_api_token.is_empty() {
            out.cloudflare_api_token = TURN_SECRET_MASK.to_string();
        }
        out
    }

    /// Нормализует поля из UI и сохраняет прежние пароли/токены, если пришла маска.
    pub fn merge_preserving_secrets(&self, prev: &Self) -> Self {
        let mut epass = trim_limit(&self.expressturn_pass, 256);
        if epass == TURN_SECRET_MASK {
            epass = trim_limit(&prev.expressturn_pass, 256);
        }

        let mut cf_tok = trim_limit(&self.cloudflare_api_token, 512);
        if cf_tok == TURN_SECRET_MASK {
            cf_tok = trim_limit(&prev.cloudflare_api_token, 512);
        }

        Self {
            mode: self.mode,
            expressturn_user: trim_limit(&self.expressturn_user, 128),
            expressturn_pass: epass,
            cloudflare_token_id: trim_limit(&self.cloudflare_token_id, 128),
            cloudflare_api_token: cf_tok,
            custom_json: trim_limit(&self.custom_json, 16384),
        }
    }

    /// Проверяет, заполнены ли учётные данные для выбранного режима TURN.
    pub fn has_credentials_for(&self, mode: TurnMode) -> bool {
        match mode {
            TurnMode::Default => true,
            TurnMode::ExpressTurn => {
                !self.expressturn_user.trim().is_empty() && !self.expressturn_pass.trim().is_empty()
            }
            TurnMode::Cloudflare => {
                !self.cloudflare_token_id.trim().is_empty()
                    && !self.cloudflare_api_token.trim().is_empty()
            }
            TurnMode::Custom => !self.custom_json.trim().is_empty(),
        }
    }

    /// Ищет первый доступный личный режим TURN (сначала предпочтительный, затем по порядку).
    pub fn detect_available_custom_mode(&self, preferred: Option<TurnMode>) -> Option<TurnMode> {
        let candidates = [
            preferred,
            Some(TurnMode::ExpressTurn),
            Some(TurnMode::Cloudflare),
            Some(TurnMode::Custom),
        ];
        candidates
            .into_iter()
            .flatten()
            .find(|&cand| cand != TurnMode::Default && self.has_credentials_for(cand))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowGeometry {
    pub width: u32,
    pub height: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

impl WindowGeometry {
    pub fn valid_size(&self) -> Option<(u32, u32)> {
        if (380..=7680).contains(&self.width) && (220..=4320).contains(&self.height) {
            Some((self.width, self.height))
        } else {
            None
        }
    }

    pub fn valid_position(&self) -> Option<(i32, i32)> {
        match (self.x, self.y) {
            (Some(x), Some(y)) if (-4000..=8000).contains(&x) && (-2000..=4000).contains(&y) => {
                Some((x, y))
            }
            _ => None,
        }
    }
}

/// Настройки интеграции с рабочим столом Windows (трей, автозапуск, поведение окна).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    /// Сворачивать в системный трей вместо выхода при нажатии «×».
    pub minimize_to_tray: bool,
    /// Запускать OPVS автоматически при входе в Windows (`HKCU\...\Run`).
    pub start_with_windows: bool,
    /// При автозапуске стартовать сразу свёрнутым в трей (`--minimized`).
    pub start_minimized: bool,
    /// Автоматически ставить видео на паузу при сворачивании окна (аудио продолжает играть).
    pub pause_on_minimize: bool,
}

/// Канал релизов для автообновления OPVS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Prerelease,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Prerelease => "prerelease",
        }
    }

    pub fn from_str_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "prerelease" | "beta" => Some(Self::Prerelease),
            _ => None,
        }
    }

    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::Prerelease,
            _ => Self::Stable,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::Stable => 0,
            Self::Prerelease => 1,
        }
    }
}

fn default_adblock_update_interval_hours() -> u32 {
    DEFAULT_ADBLOCK_UPDATE_INTERVAL_HOURS
}

/// Настройки Центра обновлений OPVS, Каталога и автообновления фильтров Shield.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesSettings {
    #[serde(default = "default_true")]
    pub auto_check_app: bool,
    pub channel: UpdateChannel,
    #[serde(default = "default_true")]
    pub auto_update_adblock: bool,
    #[serde(default = "default_adblock_update_interval_hours")]
    pub adblock_update_interval_hours: u32,
    pub last_app_check_epoch: u64,
    pub last_adblock_update_epoch: u64,
    pub skipped_version: String,
    /// Опциональное переопределение `owner/repo` для релизов (пусто = официальный репозиторий).
    pub github_repo: String,
    /// Опциональное переопределение URL `registry.json` для зеркал/тестов.
    pub catalog_url: String,
}

impl Default for UpdatesSettings {
    fn default() -> Self {
        Self {
            auto_check_app: true,
            channel: UpdateChannel::Stable,
            auto_update_adblock: true,
            adblock_update_interval_hours: DEFAULT_ADBLOCK_UPDATE_INTERVAL_HOURS,
            last_app_check_epoch: 0,
            last_adblock_update_epoch: 0,
            skipped_version: String::new(),
            github_repo: String::new(),
            catalog_url: String::new(),
        }
    }
}

impl UpdatesSettings {
    pub fn normalized_adblock_interval_hours(&self) -> u32 {
        self.adblock_update_interval_hours.clamp(
            MIN_ADBLOCK_UPDATE_INTERVAL_HOURS,
            MAX_ADBLOCK_UPDATE_INTERVAL_HOURS,
        )
    }

    pub fn sanitize(&mut self) {
        self.adblock_update_interval_hours = self.normalized_adblock_interval_hours();
        self.skipped_version = trim_limit(&self.skipped_version, 64);
        self.github_repo = trim_limit(&self.github_repo, 128);
        self.catalog_url = trim_limit(&self.catalog_url, 512);
    }

    pub fn is_adblock_update_due(&self, now_epoch_secs: u64) -> bool {
        if !self.auto_update_adblock {
            return false;
        }
        if self.last_adblock_update_epoch == 0 {
            return true;
        }
        let interval_secs = u64::from(self.normalized_adblock_interval_hours()) * 3600;
        now_epoch_secs.saturating_sub(self.last_adblock_update_epoch) >= interval_secs
    }

    pub fn is_app_check_due(&self, now_epoch_secs: u64) -> bool {
        if !self.auto_check_app {
            return false;
        }
        if self.last_app_check_epoch == 0 {
            return true;
        }
        now_epoch_secs.saturating_sub(self.last_app_check_epoch) >= APP_AUTO_CHECK_INTERVAL_SECS
    }
}

fn sanitize_layout_width(raw: Option<f32>, min_w: f32) -> Option<f32> {
    raw.filter(|w| w.is_finite() && *w >= min_w && *w <= MAX_LAYOUT_LOGICAL_W)
        .map(|w| (w * 2.0).round() / 2.0)
}

/// Состояние и геометрия открепляемого окна (`PlaylistWindow` / `ControlWindow`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FloatingWindowLayout {
    pub detached: bool,
    pub pinned: bool,
    pub opacity_pct: f32,
    pub geometry: WindowGeometry,
}

impl Default for FloatingWindowLayout {
    fn default() -> Self {
        Self {
            detached: false,
            pinned: true,
            opacity_pct: DEFAULT_FLOATING_OPACITY_PCT,
            geometry: WindowGeometry::default(),
        }
    }
}

impl FloatingWindowLayout {
    pub fn normalized_opacity(&self) -> f32 {
        if self.opacity_pct.is_finite() {
            self.opacity_pct.clamp(25.0, 100.0)
        } else {
            DEFAULT_FLOATING_OPACITY_PCT
        }
    }

    pub fn valid_size(&self) -> Option<(u32, u32)> {
        if (240..=7680).contains(&self.geometry.width)
            && (180..=4320).contains(&self.geometry.height)
        {
            Some((self.geometry.width, self.geometry.height))
        } else {
            None
        }
    }

    pub fn valid_position(&self) -> Option<(i32, i32)> {
        self.geometry.valid_position()
    }

    pub fn sanitize(&mut self) {
        self.opacity_pct = self.normalized_opacity();
        self.geometry.maximized = false;
    }
}

/// Состояние спойлеров-аккордеонов во всех 4 вкладках панели управления `F7`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlSpoilers {
    // Вкладка 0: Аудио
    pub audio_main: bool,
    pub audio_fx: bool,
    pub audio_eq: bool,
    pub audio_autoeq: bool,
    pub audio_device: bool,
    // Вкладка 1: Видео
    pub video_color: bool,
    pub video_frame: bool,
    pub video_hdr: bool,
    pub video_p2p: bool,
    // Вкладка 2: Субтитры
    pub sub_tracks: bool,
    pub sub_style: bool,
    pub sub_sync: bool,
    // Вкладка 3: Просмотр
    pub play_speed: bool,
    pub play_ab: bool,
    pub play_chapters: bool,
}

impl Default for ControlSpoilers {
    fn default() -> Self {
        Self {
            audio_main: true,
            audio_fx: false,
            audio_eq: false,
            audio_autoeq: false,
            audio_device: false,
            video_color: true,
            video_frame: false,
            video_hdr: false,
            video_p2p: false,
            sub_tracks: true,
            sub_style: false,
            sub_sync: false,
            play_speed: true,
            play_ab: false,
            play_chapters: false,
        }
    }
}

/// Пользовательская раскладка панелей, спойлеров `F7` и открепляемых окон.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiLayoutSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_sidebar_w: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_drawer_w: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_drawer_w: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_drawer_w: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_drawer_w: Option<f32>,
    pub control_spoilers: ControlSpoilers,
    pub playlist_window: FloatingWindowLayout,
    pub control_window: FloatingWindowLayout,
}

impl UiLayoutSettings {
    pub fn sanitize(&mut self) {
        self.library_sidebar_w =
            sanitize_layout_width(self.library_sidebar_w, MIN_SIDEBAR_LOGICAL_W);
        self.settings_drawer_w =
            sanitize_layout_width(self.settings_drawer_w, MIN_DRAWER_LOGICAL_W);
        self.playlist_drawer_w =
            sanitize_layout_width(self.playlist_drawer_w, MIN_DRAWER_LOGICAL_W);
        self.control_drawer_w = sanitize_layout_width(self.control_drawer_w, MIN_DRAWER_LOGICAL_W);
        self.chat_drawer_w = sanitize_layout_width(self.chat_drawer_w, MIN_DRAWER_LOGICAL_W);
        self.playlist_window.sanitize();
        self.control_window.sanitize();
    }

    pub fn set_library_sidebar_w(&mut self, width: Option<f32>) {
        self.library_sidebar_w = sanitize_layout_width(width, MIN_SIDEBAR_LOGICAL_W);
    }

    pub fn drawer_width(&self, mode: i32) -> Option<f32> {
        let raw = match mode {
            0 => self.settings_drawer_w,
            1 => self.playlist_drawer_w,
            2 => self.control_drawer_w,
            3 => self.chat_drawer_w,
            _ => None,
        };
        sanitize_layout_width(raw, MIN_DRAWER_LOGICAL_W)
    }

    pub fn set_drawer_width(&mut self, mode: i32, width: Option<f32>) {
        let clean = sanitize_layout_width(width, MIN_DRAWER_LOGICAL_W);
        match mode {
            0 => self.settings_drawer_w = clean,
            1 => self.playlist_drawer_w = clean,
            2 => self.control_drawer_w = clean,
            3 => self.chat_drawer_w = clean,
            _ => {}
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_replaygain_mode() -> String {
    "no".to_string()
}

fn default_audio_device() -> String {
    "auto".to_string()
}

pub const EQ_BAND_COUNT: usize = 15;

fn sanitize_eq_bands(values: &[Option<f32>]) -> [f32; EQ_BAND_COUNT] {
    if values.len() != EQ_BAND_COUNT {
        return [0.0; EQ_BAND_COUNT];
    }
    let mut out = [0.0; EQ_BAND_COUNT];
    for (dst, src) in out.iter_mut().zip(values.iter()) {
        *dst = match src {
            Some(v) if v.is_finite() => v.clamp(-12.0, 12.0),
            _ => 0.0,
        };
    }
    out
}

fn deserialize_eq_bands<'de, D>(deserializer: D) -> Result<[f32; EQ_BAND_COUNT], D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Vec<Option<f32>>>::deserialize(deserializer)?;
    Ok(raw
        .as_deref()
        .map(sanitize_eq_bands)
        .unwrap_or([0.0; EQ_BAND_COUNT]))
}

/// Индивидуальный звуковой профиль для конкретного устройства вывода (наушники / мониторы / ЦАП).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioDeviceProfile {
    #[serde(deserialize_with = "deserialize_eq_bands")]
    pub eq_bands: [f32; EQ_BAND_COUNT],
    pub eq_auto_preamp: bool,
    pub eq_bypass: bool,
    pub autoeq_name: String,
    pub normalization: bool,
}

impl Default for AudioDeviceProfile {
    fn default() -> Self {
        Self {
            eq_bands: [0.0; EQ_BAND_COUNT],
            eq_auto_preamp: false,
            eq_bypass: false,
            autoeq_name: String::new(),
            normalization: false,
        }
    }
}

/// Импортированный файл параметрической коррекции AutoEQ / EqualizerAPO (`ParametricEQ.txt`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAutoEqProfile {
    pub name: String,
    pub raw_txt: String,
}

/// Пользовательская закладка быстрого запуска сайта в Веб-кинотеатре (`mod-web`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebBookmark {
    pub title: String,
    pub url: String,
}

pub fn normalize_bookmark_key(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Глобальные Hi-Fi настройки звукового тракта и привязка профилей к аудиоустройствам.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioHifiSettings {
    #[serde(default = "default_true")]
    pub soxr_resampler: bool,
    #[serde(default = "default_true")]
    pub audio_dither: bool,
    pub wasapi_exclusive: bool,
    #[serde(default = "default_replaygain_mode")]
    pub replaygain_mode: String,
    #[serde(default = "default_true")]
    pub gapless: bool,
    #[serde(default = "default_audio_device")]
    pub audio_device: String,
    #[serde(default = "default_true")]
    pub auto_switch_device_profile: bool,
    pub device_profiles: BTreeMap<String, AudioDeviceProfile>,
    pub autoeq_profiles: Vec<SavedAutoEqProfile>,
}

impl Default for AudioHifiSettings {
    fn default() -> Self {
        Self {
            soxr_resampler: true,
            audio_dither: true,
            wasapi_exclusive: false,
            replaygain_mode: default_replaygain_mode(),
            gapless: true,
            audio_device: default_audio_device(),
            auto_switch_device_profile: true,
            device_profiles: BTreeMap::new(),
            autoeq_profiles: Vec::new(),
        }
    }
}

impl AudioHifiSettings {
    pub fn normalized_replaygain_mode(&self) -> &'static str {
        match self.replaygain_mode.trim().to_ascii_lowercase().as_str() {
            "track" => "track",
            "album" => "album",
            _ => "no",
        }
    }

    pub fn profile_for_device(&self, device_id: &str) -> Option<&AudioDeviceProfile> {
        let key = device_id.trim();
        if key.is_empty() {
            return None;
        }
        self.device_profiles.get(key)
    }

    pub fn set_profile_for_device(&mut self, device_id: &str, profile: AudioDeviceProfile) {
        let key = device_id.trim();
        if key.is_empty() {
            return;
        }
        self.device_profiles.insert(key.to_string(), profile);
    }

    pub fn upsert_autoeq(&mut self, name: String, raw_txt: String) {
        let clean_name = trim_limit(&name, 96);
        let clean_txt = trim_limit(&raw_txt, 32_768);
        if clean_name.is_empty() || clean_txt.is_empty() {
            return;
        }
        if let Some(existing) = self
            .autoeq_profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&clean_name))
        {
            existing.name = clean_name;
            existing.raw_txt = clean_txt;
            return;
        }
        if self.autoeq_profiles.len() >= 64 {
            self.autoeq_profiles.remove(0);
        }
        self.autoeq_profiles.push(SavedAutoEqProfile {
            name: clean_name,
            raw_txt: clean_txt,
        });
    }

    pub fn remove_autoeq(&mut self, name: &str) -> bool {
        let before = self.autoeq_profiles.len();
        self.autoeq_profiles
            .retain(|p| !p.name.eq_ignore_ascii_case(name.trim()));
        let removed = self.autoeq_profiles.len() != before;
        if removed {
            for prof in self.device_profiles.values_mut() {
                if prof.autoeq_name.eq_ignore_ascii_case(name.trim()) {
                    prof.autoeq_name.clear();
                }
            }
        }
        removed
    }

    pub fn find_autoeq(&self, name: &str) -> Option<&SavedAutoEqProfile> {
        let target = name.trim();
        if target.is_empty() {
            return None;
        }
        self.autoeq_profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(target))
    }
}

pub const CURRENT_CONFIG_VERSION: u32 = 3;

fn legacy_config_version() -> u32 {
    0
}

fn default_language() -> String {
    "ru".to_string()
}

fn default_volume_max() -> f32 {
    100.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(default = "legacy_config_version")]
    pub config_version: u32,
    #[serde(default = "default_language")]
    pub language: String,
    pub theme: String,
    pub accent: String,
    pub skin_texture: String,
    pub volume: f32,
    #[serde(default = "default_volume_max")]
    pub volume_max: f32,
    pub enabled_modules: Vec<String>,
    pub enabled_plugins: Vec<String>,
    pub turn_settings: TurnSettings,
    pub last_custom_turn_mode: String,
    pub ice_servers: Vec<IceServerConfig>,
    pub web_blocker: String,
    pub web_extension_path: String,
    pub web_bookmarks: Vec<WebBookmark>,
    pub indexed_folders: Vec<String>,
    pub window_geometry: WindowGeometry,
    pub desktop: DesktopSettings,
    pub updates: UpdatesSettings,
    pub ui_layout: UiLayoutSettings,
    pub audio_hifi: AudioHifiSettings,
    pub keymap: Keymap,
    pub voice_input_device: String,
    pub voice_output_device: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            language: default_language(),
            theme: "builtin:studio-dark".to_string(),
            accent: String::new(),
            skin_texture: String::new(),
            volume: 80.0,
            volume_max: default_volume_max(),
            enabled_modules: vec![
                "mod-library".to_string(),
                "mod-party".to_string(),
                "mod-voice".to_string(),
                "mod-p2p-stream".to_string(),
                "mod-web".to_string(),
            ],
            enabled_plugins: Vec::new(),
            turn_settings: TurnSettings::default(),
            last_custom_turn_mode: String::new(),
            ice_servers: Vec::new(),
            web_blocker: "builtin".to_string(),
            web_extension_path: String::new(),
            web_bookmarks: Vec::new(),
            indexed_folders: Vec::new(),
            window_geometry: WindowGeometry::default(),
            desktop: DesktopSettings::default(),
            updates: UpdatesSettings::default(),
            ui_layout: UiLayoutSettings::default(),
            audio_hifi: AudioHifiSettings::default(),
            keymap: Keymap::default(),
            voice_input_device: String::new(),
            voice_output_device: String::new(),
        }
    }
}

impl AppConfig {
    /// Одноразовая миграция старых `opvs_config.json`: включает новые модули и убирает выведенные из ядра.
    pub fn migrate(&mut self) -> bool {
        let mut changed = false;
        if self.config_version < 2 {
            if !self.enabled_modules.iter().any(|m| m == "mod-web") {
                self.enabled_modules.push("mod-web".to_string());
            }
            changed = true;
        }
        if self.config_version < 3 {
            self.enabled_modules.retain(|m| m != "mod-yt");
            self.config_version = CURRENT_CONFIG_VERSION;
            changed = true;
        }
        changed
    }

    pub fn normalized_language(&self) -> &'static str {
        if self.language.eq_ignore_ascii_case("en") {
            "en"
        } else {
            "ru"
        }
    }

    pub fn normalized_volume_max(&self) -> f32 {
        if self.volume_max.is_finite() {
            self.volume_max.clamp(50.0, 130.0)
        } else {
            default_volume_max()
        }
    }

    pub fn is_plugin_enabled(&self, plugin_id: &str) -> bool {
        let key = plugin_id.trim();
        if key.is_empty() {
            return false;
        }
        self.enabled_plugins
            .iter()
            .any(|id| id.eq_ignore_ascii_case(key))
    }

    pub fn set_plugin_enabled(&mut self, plugin_id: &str, enabled: bool) -> bool {
        let key = trim_limit(plugin_id, 64).to_ascii_lowercase();
        if key.is_empty() {
            return false;
        }
        if enabled {
            if self.is_plugin_enabled(&key) {
                return false;
            }
            if self.enabled_plugins.len() >= 128 {
                return false;
            }
            self.enabled_plugins.push(key);
            true
        } else {
            let before = self.enabled_plugins.len();
            self.enabled_plugins
                .retain(|id| !id.eq_ignore_ascii_case(&key));
            self.enabled_plugins.len() != before
        }
    }

    pub fn is_web_bookmarked(&self, url: &str) -> bool {
        let key = normalize_bookmark_key(url);
        if key.is_empty() {
            return false;
        }
        self.web_bookmarks
            .iter()
            .any(|b| normalize_bookmark_key(&b.url) == key)
    }

    pub fn upsert_web_bookmark(&mut self, title: String, url: String) -> bool {
        let clean_url = trim_limit(&url, 2048);
        let low = clean_url.to_ascii_lowercase();
        if !(low.starts_with("http://") || low.starts_with("https://")) {
            return false;
        }
        let clean_title = trim_limit(&title, 48);
        let final_title = if clean_title.is_empty() {
            clean_url.clone()
        } else {
            clean_title
        };
        let key = normalize_bookmark_key(&clean_url);
        if let Some(existing) = self
            .web_bookmarks
            .iter_mut()
            .find(|b| normalize_bookmark_key(&b.url) == key)
        {
            existing.title = final_title;
            existing.url = clean_url;
            return true;
        }
        if self.web_bookmarks.len() >= 32 {
            self.web_bookmarks.remove(0);
        }
        self.web_bookmarks.push(WebBookmark {
            title: final_title,
            url: clean_url,
        });
        true
    }

    pub fn remove_web_bookmark(&mut self, url: &str) -> bool {
        let key = normalize_bookmark_key(url);
        if key.is_empty() {
            return false;
        }
        let before = self.web_bookmarks.len();
        self.web_bookmarks
            .retain(|b| normalize_bookmark_key(&b.url) != key);
        self.web_bookmarks.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_and_legacy_migration_enable_mod_web() {
        let fresh = AppConfig::default();
        assert_eq!(fresh.config_version, CURRENT_CONFIG_VERSION);
        assert_eq!(fresh.normalized_language(), "ru");
        assert_eq!(fresh.theme, "builtin:studio-dark");
        assert_eq!(fresh.normalized_volume_max(), 100.0);
        assert!(fresh.accent.is_empty());
        assert!(fresh.skin_texture.is_empty());
        assert!(fresh.enabled_modules.iter().any(|m| m == "mod-web"));
        assert!(fresh.enabled_plugins.is_empty());
        assert_eq!(fresh.web_blocker, "builtin");
        assert!(fresh.web_extension_path.is_empty());
        assert!(fresh.web_bookmarks.is_empty());
        assert!(fresh.audio_hifi.soxr_resampler);
        assert!(fresh.audio_hifi.audio_dither);
        assert!(fresh.audio_hifi.gapless);
        assert!(fresh.keymap.is_default());
        assert!(fresh.updates.auto_check_app);
        assert_eq!(fresh.updates.channel, UpdateChannel::Stable);
        assert!(fresh.updates.auto_update_adblock);
        assert_eq!(
            fresh.updates.adblock_update_interval_hours,
            DEFAULT_ADBLOCK_UPDATE_INTERVAL_HOURS
        );
        assert!(fresh.voice_input_device.is_empty());
        assert!(fresh.voice_output_device.is_empty());

        let mut legacy = AppConfig {
            config_version: 0,
            enabled_modules: vec!["mod-party".to_string()],
            ..AppConfig::default()
        };
        assert!(legacy.migrate());
        assert_eq!(legacy.config_version, CURRENT_CONFIG_VERSION);
        assert!(legacy.enabled_modules.iter().any(|m| m == "mod-web"));
        // Повторная миграция не возвращает модуль, если пользователь сам его выключил
        legacy.enabled_modules.retain(|m| m != "mod-web");
        assert!(!legacy.migrate());
        assert!(!legacy.enabled_modules.iter().any(|m| m == "mod-web"));
    }

    #[test]
    fn updates_settings_defaults_sanitizes_and_schedules_due_checks() {
        let mut up = UpdatesSettings::default();
        assert_eq!(
            UpdateChannel::from_str_id("beta"),
            Some(UpdateChannel::Prerelease)
        );
        assert_eq!(UpdateChannel::from_index(1), UpdateChannel::Prerelease);
        assert_eq!(UpdateChannel::Prerelease.to_index(), 1);

        // Первый запуск (last_* == 0) всегда требует проверки/обновления
        assert!(up.is_app_check_due(1_000_000));
        assert!(up.is_adblock_update_due(1_000_000));

        up.last_app_check_epoch = 1_000_000;
        up.last_adblock_update_epoch = 1_000_000;
        assert!(!up.is_app_check_due(1_000_000 + APP_AUTO_CHECK_INTERVAL_SECS - 1));
        assert!(up.is_app_check_due(1_000_000 + APP_AUTO_CHECK_INTERVAL_SECS));

        assert!(!up.is_adblock_update_due(1_000_000 + 24 * 3600 - 1));
        assert!(up.is_adblock_update_due(1_000_000 + 24 * 3600));

        up.auto_check_app = false;
        up.auto_update_adblock = false;
        assert!(!up.is_app_check_due(2_000_000));
        assert!(!up.is_adblock_update_due(2_000_000));

        up.adblock_update_interval_hours = 1;
        up.skipped_version = "  v1.2.3  ".to_string();
        up.github_repo = "  owner/opvs  ".to_string();
        up.sanitize();
        assert_eq!(
            up.adblock_update_interval_hours,
            MIN_ADBLOCK_UPDATE_INTERVAL_HOURS
        );
        assert_eq!(up.skipped_version, "v1.2.3");
        assert_eq!(up.github_repo, "owner/opvs");

        up.adblock_update_interval_hours = 9999;
        up.sanitize();
        assert_eq!(
            up.adblock_update_interval_hours,
            MAX_ADBLOCK_UPDATE_INTERVAL_HOURS
        );
    }

    #[test]
    fn enabled_plugins_toggle_dedup_and_case_insensitive() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.is_plugin_enabled("yt-dlp"));
        assert!(cfg.set_plugin_enabled("YT-DLP", true));
        assert!(cfg.is_plugin_enabled("yt-dlp"));
        assert!(!cfg.set_plugin_enabled("yt-dlp", true));
        assert_eq!(cfg.enabled_plugins, vec!["yt-dlp"]);
        assert!(cfg.set_plugin_enabled("YT-DLP", false));
        assert!(!cfg.is_plugin_enabled("yt-dlp"));
        assert!(!cfg.set_plugin_enabled("yt-dlp", false));
    }

    #[test]
    fn turn_quick_toggle_detects_preferred_or_available_credentials() {
        let mut ts = TurnSettings::default();
        assert_eq!(ts.detect_available_custom_mode(None), None);

        ts.cloudflare_token_id = "id123".into();
        ts.cloudflare_api_token = "tok456".into();
        assert_eq!(
            ts.detect_available_custom_mode(None),
            Some(TurnMode::Cloudflare)
        );

        ts.expressturn_user = "u".into();
        ts.expressturn_pass = "p".into();
        assert_eq!(
            ts.detect_available_custom_mode(Some(TurnMode::Cloudflare)),
            Some(TurnMode::Cloudflare)
        );
        assert_eq!(
            ts.detect_available_custom_mode(None),
            Some(TurnMode::ExpressTurn)
        );
    }

    #[test]
    fn window_geometry_validates_bounds_and_rejects_minimized() {
        let def = WindowGeometry::default();
        assert_eq!(def.valid_size(), None);
        assert_eq!(def.valid_position(), None);

        let ok = WindowGeometry {
            width: 1640,
            height: 980,
            x: Some(120),
            y: Some(80),
            maximized: false,
        };
        assert_eq!(ok.valid_size(), Some((1640, 980)));
        assert_eq!(ok.valid_position(), Some((120, 80)));

        let minimized = WindowGeometry {
            width: 160,
            height: 28,
            x: Some(-32000),
            y: Some(-32000),
            maximized: false,
        };
        assert_eq!(minimized.valid_size(), None);
        assert_eq!(minimized.valid_position(), None);
    }

    #[test]
    fn audio_hifi_manages_device_and_autoeq_profiles() {
        let def = AudioDeviceProfile::default();
        assert_eq!(def.eq_bands, [0.0; EQ_BAND_COUNT]);
        assert!(!def.eq_auto_preamp);
        assert!(!def.eq_bypass);

        // Старый 10-полосный массив безопасно мигрируется в нули без падения загрузки конфига
        assert_eq!(sanitize_eq_bands(&[Some(3.0); 10]), [0.0; EQ_BAND_COUNT]);
        let mut raw_15 = [Some(0.0); EQ_BAND_COUNT];
        raw_15[0] = Some(20.0);
        raw_15[1] = Some(-15.0);
        raw_15[2] = Some(f32::NAN);
        raw_15[3] = None;
        raw_15[4] = Some(3.5);
        let sanitized = sanitize_eq_bands(&raw_15);
        assert_eq!(sanitized[0], 12.0);
        assert_eq!(sanitized[1], -12.0);
        assert_eq!(sanitized[2], 0.0);
        assert_eq!(sanitized[3], 0.0);
        assert_eq!(sanitized[4], 3.5);

        let mut hifi = AudioHifiSettings::default();
        hifi.upsert_autoeq(
            "HD 600".into(),
            "Preamp: -6 dB\nFilter 1: ON PK Fc 100 Hz Gain 4 dB Q 0.7".into(),
        );
        assert!(hifi.find_autoeq("hd 600").is_some());

        let mut bands = [0.0; EQ_BAND_COUNT];
        bands[0] = 2.0;
        hifi.set_profile_for_device(
            "wasapi/{g6}",
            AudioDeviceProfile {
                eq_bands: bands,
                autoeq_name: "HD 600".into(),
                ..AudioDeviceProfile::default()
            },
        );
        assert_eq!(
            hifi.profile_for_device("wasapi/{g6}").unwrap().autoeq_name,
            "HD 600"
        );

        assert!(hifi.remove_autoeq("hd 600"));
        assert!(hifi.find_autoeq("HD 600").is_none());
        // Удаление AutoEQ очищает битую ссылку в профиле устройства
        assert!(hifi
            .profile_for_device("wasapi/{g6}")
            .unwrap()
            .autoeq_name
            .is_empty());
    }

    #[test]
    fn web_bookmarks_upsert_dedup_and_remove() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.upsert_web_bookmark("Bad".into(), "javascript:alert(1)".into()));
        assert!(cfg.upsert_web_bookmark("Example Cinema".into(), "https://example.com/".into()));
        assert!(cfg.is_web_bookmarked("https://example.com"));
        assert!(cfg.upsert_web_bookmark("Example HD".into(), "https://example.com".into()));
        assert_eq!(cfg.web_bookmarks.len(), 1);
        assert_eq!(cfg.web_bookmarks[0].title, "Example HD");
        assert!(cfg.remove_web_bookmark("https://example.com/"));
        assert!(!cfg.is_web_bookmarked("https://example.com"));
    }

    #[test]
    fn ui_layout_defaults_sanitizes_widths_and_floating_geometry() {
        let mut layout = UiLayoutSettings::default();
        // Основные 4 спойлера раскрыты по умолчанию, вторичные — свёрнуты
        assert!(layout.control_spoilers.audio_main);
        assert!(!layout.control_spoilers.audio_eq);
        assert!(!layout.control_spoilers.audio_fx);
        assert!(layout.control_spoilers.video_color);
        assert!(!layout.control_spoilers.video_frame);
        assert!(layout.control_spoilers.sub_tracks);
        assert!(!layout.control_spoilers.sub_style);
        assert!(layout.control_spoilers.play_speed);
        assert!(!layout.control_spoilers.play_ab);

        layout.control_spoilers.audio_eq = true;
        layout.playlist_window.opacity_pct = 15.0;
        assert!(layout.control_spoilers.audio_eq);

        // Ширины без искусственного потолка под 540px, но с защитой от мусора
        layout.set_library_sidebar_w(Some(900.25));
        assert_eq!(layout.library_sidebar_w, Some(900.5));
        layout.set_library_sidebar_w(Some(80.0));
        assert_eq!(layout.library_sidebar_w, None);

        layout.set_drawer_width(0, Some(720.0));
        layout.set_drawer_width(3, Some(f32::NAN));
        layout.set_drawer_width(2, Some(100.0));
        assert_eq!(layout.drawer_width(0), Some(720.0));
        assert_eq!(layout.drawer_width(3), None);
        assert_eq!(layout.drawer_width(2), None);

        layout.playlist_window.geometry.width = 360;
        layout.playlist_window.geometry.height = 460;
        layout.playlist_window.geometry.x = Some(120);
        layout.playlist_window.geometry.y = Some(80);
        layout.playlist_window.geometry.maximized = true;
        layout.control_window.opacity_pct = f32::INFINITY;
        layout.sanitize();
        assert_eq!(layout.playlist_window.valid_size(), Some((360, 460)));
        assert_eq!(layout.playlist_window.valid_position(), Some((120, 80)));
        assert_eq!(layout.playlist_window.opacity_pct, 25.0);
        assert!(!layout.playlist_window.geometry.maximized);
        layout.playlist_window.geometry.width = 200;
        assert_eq!(layout.playlist_window.valid_size(), None);
        assert_eq!(
            layout.control_window.opacity_pct,
            DEFAULT_FLOATING_OPACITY_PCT
        );
    }
}
