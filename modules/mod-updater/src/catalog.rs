use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use opvs_core::paths::AppPaths;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::download::{
    build_download_client, build_http_client, download_to_file, extract_zip_file_safe,
    is_allowed_download_url, normalize_sha256_hex, read_response_bytes_capped, sha256_file,
    validate_safe_filename_segment, DownloadOptions, DownloadProgress, DEFAULT_MAX_UNPACKED_BYTES,
};
use crate::github::{normalize_github_repo, parse_sha256sums};
use crate::version::{is_newer_catalog_version, meets_min_version};

pub const CATALOG_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/opvs-app/opvs/main/data/catalog/registry.json";

const MAX_REGISTRY_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CATALOG_ITEMS: usize = 512;
const MAX_ARCHIVE_BYTES: u64 = 350 * 1024 * 1024;
const MAX_BINARY_UNPACKED_BYTES: u64 = 768 * 1024 * 1024;
const MAX_UPSTREAM_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_UPSTREAM_SUMS_BYTES: usize = 512 * 1024;
const DOWNLOAD_READ_TIMEOUT_SECS: u64 = 30;
const DOWNLOAD_MAX_TOTAL_SECS: u64 = 30 * 60;
const ZERO_SHA256: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogKind {
    Plugin,
    Skin,
    Binary,
}

impl CatalogKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plugin => "plugin",
            Self::Skin => "skin",
            Self::Binary => "binary",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogPackageFormat {
    Zip,
    Exe,
}

/// Декларация прямого апстрим-источника в GitHub Releases (для `yt-dlp.exe`, `ffmpeg.exe` и т.п.),
/// чтобы Каталог сам забирал свежую версию, URL и SHA-256 без ручных правок `registry.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamGitHubRelease {
    /// Репозиторий GitHub в формате `owner/repo` (например, `yt-dlp/yt-dlp`).
    pub repo: String,
    /// Тег релиза (`""` или `"latest"` -> `/releases/latest`, иначе `/releases/tags/<tag>`).
    pub release_tag: String,
    /// Точное имя ассета (например, `yt-dlp.exe` или `ffmpeg-master-latest-win64-gpl.zip`).
    pub asset_name: String,
    /// Опциональное имя файла контрольных сумм в релизе (`SHA2-256SUMS`, `checksums.sha256`).
    /// Если не задан или не найден, используется нативный `digest` (`sha256:...`) от GitHub API.
    pub checksum_asset: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogEntry {
    pub id: String,
    pub kind: CatalogKind,
    pub name: String,
    pub name_en: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub description_en: String,
    pub min_opvs_version: String,
    pub format: CatalogPackageFormat,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
    /// Относительный целевой путь (`plugins/<id>`, `data/themes/<name>`, `assets/<bin>.exe`, `plugins/<id>/bin/<bin>.exe`).
    pub install_rel_path: String,
    /// Имя исполняемого файла внутри ZIP для `CatalogKind::Binary` (если отличается от имени цели).
    pub executable_name: String,
    /// Прямой апстрим-релиз на GitHub (динамически подставляет актуальные `version`, `url`, `sha256`, `size_bytes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_github: Option<UpstreamGitHubRelease>,
    /// Зависимости по ID других элементов каталога (например, `["yt-dlp-bin", "ffmpeg-ytdlp"]`).
    pub depends_on: Vec<String>,
    pub tags: Vec<String>,
}

impl Default for CatalogEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: CatalogKind::Plugin,
            name: String::new(),
            name_en: String::new(),
            version: "0.1.0".to_string(),
            author: String::new(),
            description: String::new(),
            description_en: String::new(),
            min_opvs_version: String::new(),
            format: CatalogPackageFormat::Zip,
            url: String::new(),
            sha256: String::new(),
            size_bytes: 0,
            install_rel_path: String::new(),
            executable_name: String::new(),
            upstream_github: None,
            depends_on: Vec::new(),
            tags: Vec::new(),
        }
    }
}

impl CatalogEntry {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogRegistry {
    pub schema_version: u32,
    pub updated_at: String,
    pub items: Vec<CatalogEntry>,
}

impl Default for CatalogRegistry {
    fn default() -> Self {
        Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            updated_at: String::new(),
            items: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledCatalogEntry {
    pub id: String,
    pub kind: CatalogKind,
    pub version: String,
    pub sha256: String,
    pub install_rel_path: String,
    pub installed_at_epoch: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogStateFile {
    pub entries: BTreeMap<String, InstalledCatalogEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct CatalogHttpCache {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub registry: CatalogRegistry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogItemStatus {
    NotInstalled,
    Installed,
    UpdateAvailable,
    Incompatible,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogViewItem {
    pub entry: CatalogEntry,
    pub installed: Option<InstalledCatalogEntry>,
    pub status: CatalogItemStatus,
    pub missing_deps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogFetchOutcome {
    pub registry: CatalogRegistry,
    pub from_cache: bool,
    pub not_modified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogInstallReport {
    pub id: String,
    pub kind: CatalogKind,
    pub version: String,
    pub sha256: String,
    pub install_path: PathBuf,
    pub replaced_existing: bool,
}

#[derive(Debug, Deserialize)]
struct UpstreamGhRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<UpstreamGhAsset>,
}

#[derive(Debug, Deserialize)]
struct UpstreamGhAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

pub fn resolve_catalog_url(override_url: &str) -> Result<String> {
    let trimmed = override_url.trim();
    let candidate = if trimmed.is_empty() {
        DEFAULT_CATALOG_URL
    } else {
        trimmed
    };
    if !is_allowed_download_url(candidate) {
        bail!("Недопустимый URL каталога (требуется HTTPS): {candidate}");
    }
    Ok(candidate.to_string())
}

pub fn validate_catalog_id(raw: &str) -> Result<String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.len() < 2 || id.len() > 64 {
        bail!("catalog item id должен быть длиной от 2 до 64 символов");
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        bail!("catalog item id должен начинаться с буквы или цифры");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        bail!("catalog item id допускает только [a-z0-9_-]");
    }
    Ok(id)
}

fn validate_upstream_spec(raw: UpstreamGitHubRelease) -> Result<UpstreamGitHubRelease> {
    let repo = normalize_github_repo(&raw.repo)?;
    let release_tag = raw.release_tag.trim().to_string();
    if !release_tag.is_empty()
        && (release_tag.len() > 64
            || release_tag.contains('/')
            || release_tag.contains('\\')
            || release_tag.contains(".."))
    {
        bail!("Некорректный тег апстрим-релиза: '{release_tag}'");
    }
    let asset_name = validate_safe_filename_segment(&raw.asset_name, "имени ассета апстрима")?;
    let checksum_asset = if raw.checksum_asset.trim().is_empty() {
        String::new()
    } else {
        validate_safe_filename_segment(
            &raw.checksum_asset,
            "имени файла контрольных сумм апстрима",
        )?
    };
    Ok(UpstreamGitHubRelease {
        repo,
        release_tag,
        asset_name,
        checksum_asset,
    })
}

fn is_placeholder_sha256(sha: &str) -> bool {
    let trimmed = sha.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case(ZERO_SHA256)
}

fn parse_github_asset_digest(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    let hex = s
        .strip_prefix("sha256:")
        .or_else(|| s.strip_prefix("SHA256:"))?;
    normalize_sha256_hex(hex)
}

fn iso_date_to_calver(raw: Option<&str>) -> Option<String> {
    let date_part = raw?.trim().get(0..10)?;
    let bytes = date_part.as_bytes();
    if bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
    {
        Some(date_part.replace('-', "."))
    } else {
        None
    }
}

fn derive_upstream_version(
    tag_name: &str,
    asset_updated_at: Option<&str>,
    release_published_at: Option<&str>,
    fallback: &str,
) -> String {
    let clean_tag = tag_name.trim().trim_start_matches(['v', 'V']).trim();
    let rolling_tag = clean_tag.is_empty()
        || clean_tag.eq_ignore_ascii_case("latest")
        || clean_tag.eq_ignore_ascii_case("nightly")
        || clean_tag.eq_ignore_ascii_case("autobuild")
        || !clean_tag.chars().any(|c| c.is_ascii_digit());

    if !rolling_tag {
        return clean_tag.chars().take(32).collect();
    }
    if let Some(calver) =
        iso_date_to_calver(asset_updated_at).or_else(|| iso_date_to_calver(release_published_at))
    {
        return calver;
    }
    if !fallback.trim().is_empty() {
        fallback.trim().to_string()
    } else {
        "latest".to_string()
    }
}

fn upstream_release_api_url(spec: &UpstreamGitHubRelease) -> String {
    let tag = spec.release_tag.trim();
    if tag.is_empty() || tag.eq_ignore_ascii_case("latest") {
        format!("https://api.github.com/repos/{}/releases/latest", spec.repo)
    } else {
        format!(
            "https://api.github.com/repos/{}/releases/tags/{tag}",
            spec.repo
        )
    }
}

/// Разрешает актуальную версию, URL и SHA-256 элемента каталога из указанного GitHub Releases API URL.
pub async fn resolve_upstream_github_entry_from_url(
    client: &reqwest::Client,
    api_url: &str,
    entry: &CatalogEntry,
) -> Result<CatalogEntry> {
    let spec = entry
        .upstream_github
        .as_ref()
        .ok_or_else(|| anyhow!("У элемента '{}' не задан upstream_github", entry.id))?;
    if !is_allowed_download_url(api_url) {
        bail!("Недопустимый URL апстрим-релиза: {api_url}");
    }

    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .with_context(|| format!("Ошибка запроса апстрим-релиза {}", spec.repo))?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        bail!(
            "Превышен лимит запросов GitHub API (HTTP {}), попробуй позже",
            status.as_u16()
        );
    }
    if !status.is_success() {
        bail!("Апстрим {} вернул HTTP {}", spec.repo, status.as_u16());
    }

    let raw = read_response_bytes_capped(
        resp,
        MAX_UPSTREAM_JSON_BYTES,
        &format!("Ответ апстрима {}", spec.repo),
    )
    .await?;

    let rel: UpstreamGhRelease = serde_json::from_slice(&raw)
        .with_context(|| format!("Некорректный JSON релиза {}", spec.repo))?;
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.trim().eq_ignore_ascii_case(&spec.asset_name))
        .ok_or_else(|| {
            anyhow!(
                "В релизе {} не найден ассет '{}'",
                spec.repo,
                spec.asset_name
            )
        })?;
    let safe_asset_name = validate_safe_filename_segment(&asset.name, "имени ассета апстрима")?;
    if !is_allowed_download_url(&asset.browser_download_url) {
        bail!(
            "Небезопасный URL ассета '{safe_asset_name}' в релизе {}",
            spec.repo
        );
    }

    // Приоритет верификации: 1) файл контрольных сумм (SHA2-256SUMS / checksums.sha256); 2) GitHub asset.digest.
    let mut resolved_sha = None;
    if !spec.checksum_asset.is_empty() {
        if let Some(sums_asset) = rel
            .assets
            .iter()
            .find(|a| a.name.trim().eq_ignore_ascii_case(&spec.checksum_asset))
        {
            if is_allowed_download_url(&sums_asset.browser_download_url) {
                if let Ok(sums_resp) = client.get(&sums_asset.browser_download_url).send().await {
                    if let Ok(ok_resp) = sums_resp.error_for_status() {
                        if let Ok(bytes) = read_response_bytes_capped(
                            ok_resp,
                            MAX_UPSTREAM_SUMS_BYTES,
                            "Файл контрольных сумм апстрима",
                        )
                        .await
                        {
                            if !bytes.is_empty() {
                                let map = parse_sha256sums(&String::from_utf8_lossy(&bytes));
                                let key = safe_asset_name.to_ascii_lowercase();
                                resolved_sha = map.get(&key).cloned();
                            }
                        }
                    }
                }
            }
        }
    }
    if resolved_sha.is_none() {
        resolved_sha = parse_github_asset_digest(asset.digest.as_deref());
    }
    let sha256 = resolved_sha.ok_or_else(|| {
        anyhow!(
            "В релизе {} отсутствует SHA-256 для '{safe_asset_name}'",
            spec.repo
        )
    })?;

    let derived_version = derive_upstream_version(
        &rel.tag_name,
        asset.updated_at.as_deref(),
        rel.published_at.as_deref(),
        &entry.version,
    );
    let mut updated = entry.clone();
    updated.version = validate_safe_filename_segment(&derived_version, "версии апстрима")?;
    updated.url = asset.browser_download_url.clone();
    updated.sha256 = sha256;
    updated.size_bytes = asset.size;
    Ok(updated)
}

/// Разрешает свежие данные (`version`, `url`, `sha256`, `size_bytes`) для всех элементов реестра,
/// у которых задан `upstream_github` (мягкий best-effort: при сбое сети сохраняет предыдущие поля).
pub async fn enrich_registry_with_upstreams(registry: &mut CatalogRegistry) -> usize {
    let has_any = registry.items.iter().any(|i| i.upstream_github.is_some());
    if !has_any {
        return 0;
    }
    let Ok(client) = build_http_client(Duration::from_secs(15)) else {
        return 0;
    };

    let mut resolved_count = 0usize;
    for item in &mut registry.items {
        let Some(ref spec) = item.upstream_github else {
            continue;
        };
        let api_url = upstream_release_api_url(spec);
        match resolve_upstream_github_entry_from_url(&client, &api_url, item).await {
            Ok(fresh) => {
                info!(
                    id = %fresh.id,
                    repo = %spec.repo,
                    version = %fresh.version,
                    size = fresh.size_bytes,
                    "Resolved upstream GitHub release for catalog binary"
                );
                *item = fresh;
                resolved_count += 1;
            }
            Err(err) => {
                warn!(
                    id = %item.id,
                    repo = %spec.repo,
                    error = %err,
                    "Upstream GitHub release lookup failed; keeping registry/cached metadata"
                );
            }
        }
    }
    resolved_count
}

/// Нормализует и проверяет `install_rel_path` по жёсткому allowlist:
/// - `plugin`: `plugins/<id>`
/// - `skin`: `data/themes/<name>`
/// - `binary`: `plugins/<plugin>/bin/<file.exe>` или `assets/<file.exe>` (кроме ядра `opvs.exe` / `libmpv-2.dll` / `opvs_icons.dll`).
pub fn validate_catalog_target_rel_path(kind: CatalogKind, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim().replace('\\', "/");
    let trimmed = trimmed.trim_matches('/');
    if trimmed.is_empty() || trimmed.len() > 160 {
        bail!("Некорректный целевой путь каталога: '{raw}'");
    }

    let rel = Path::new(trimmed);
    let mut parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().to_ascii_lowercase()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Целевой путь каталога выходит за пределы разрешённой области: '{raw}'");
            }
        }
    }

    let valid = match kind {
        CatalogKind::Plugin => parts.len() == 2 && parts[0] == "plugins",
        CatalogKind::Skin => parts.len() == 3 && parts[0] == "data" && parts[1] == "themes",
        CatalogKind::Binary => {
            let is_exe = parts
                .last()
                .is_some_and(|f| f.ends_with(".exe") && !f.starts_with('.'));
            let is_core_forbidden = parts.last().is_some_and(|f| {
                matches!(
                    f.as_str(),
                    "opvs.exe" | "opvs-updater.exe" | "libmpv-2.dll" | "opvs_icons.dll"
                )
            });
            let in_plugin_bin = parts.len() == 4 && parts[0] == "plugins" && parts[2] == "bin";
            let in_assets = parts.len() == 2 && parts[0] == "assets";
            is_exe && !is_core_forbidden && (in_plugin_bin || in_assets)
        }
    };

    if !valid {
        bail!("Целевой путь '{}' не разрешён для типа {:?}", raw, kind);
    }

    Ok(PathBuf::from(trimmed))
}

/// Разбирает и валидирует `registry.json` без обращения к сети.
pub fn parse_and_validate_registry(raw: &str) -> Result<CatalogRegistry> {
    if raw.len() > MAX_REGISTRY_JSON_BYTES {
        bail!("registry.json превышает допустимый размер");
    }
    let mut reg: CatalogRegistry =
        serde_json::from_str(raw).context("Ошибка парсинга registry.json")?;
    if reg.schema_version != CATALOG_SCHEMA_VERSION {
        bail!(
            "Неподдерживаемая версия схемы каталога: {} (ожидается {})",
            reg.schema_version,
            CATALOG_SCHEMA_VERSION
        );
    }
    if reg.items.len() > MAX_CATALOG_ITEMS {
        bail!("Слишком много элементов в каталоге ({})", reg.items.len());
    }

    let mut seen = HashSet::new();
    let mut clean_items = Vec::with_capacity(reg.items.len());
    for mut item in reg.items {
        item.id = validate_catalog_id(&item.id)?;
        if !seen.insert(item.id.clone()) {
            bail!("Дублирующийся ID элемента в каталоге: {}", item.id);
        }
        item.name = item.name.trim().chars().take(80).collect();
        if item.name.is_empty() {
            bail!("Пустое имя элемента каталога '{}'", item.id);
        }
        item.name_en = item.name_en.trim().chars().take(80).collect();
        item.version = validate_safe_filename_segment(&item.version, "версии элемента каталога")?;
        if item.version.len() > 32 {
            bail!("Слишком длинная версия элемента каталога '{}'", item.id);
        }
        item.author = item.author.trim().chars().take(64).collect();
        item.description = item.description.trim().chars().take(280).collect();
        item.description_en = item.description_en.trim().chars().take(280).collect();
        item.min_opvs_version = item.min_opvs_version.trim().chars().take(32).collect();

        item.upstream_github = match item.upstream_github.take() {
            Some(spec) => Some(validate_upstream_spec(spec)?),
            None => None,
        };
        let has_upstream = item.upstream_github.is_some();

        item.url = item.url.trim().to_string();
        if (!item.url.is_empty() || !has_upstream) && !is_allowed_download_url(&item.url) {
            bail!(
                "Недопустимый URL элемента каталога '{}': {}",
                item.id,
                item.url
            );
        }

        let sha_trimmed = item.sha256.trim();
        if sha_trimmed.is_empty() && has_upstream {
            item.sha256.clear();
        } else {
            item.sha256 = normalize_sha256_hex(sha_trimmed)
                .ok_or_else(|| anyhow!("Некорректный SHA-256 элемента каталога '{}'", item.id))?;
        }

        let rel = validate_catalog_target_rel_path(item.kind, &item.install_rel_path)?;
        item.install_rel_path = rel.to_string_lossy().replace('\\', "/");
        item.executable_name = if item.executable_name.trim().is_empty() {
            String::new()
        } else {
            validate_safe_filename_segment(&item.executable_name, "executable_name")?
        };
        item.depends_on = item
            .depends_on
            .into_iter()
            .filter_map(|d| validate_catalog_id(&d).ok())
            .collect();
        item.tags.truncate(12);
        clean_items.push(item);
    }

    reg.items = clean_items;
    Ok(reg)
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("opvs_tmp")
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes)?;
    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        fs::write(path, bytes)?;
    }
    Ok(())
}

/// Загружает локальное состояние установленных элементов каталога (`opvs_catalog_state.json`).
pub fn load_catalog_state(paths: &AppPaths) -> CatalogStateFile {
    fs::read_to_string(paths.catalog_state_file())
        .ok()
        .and_then(|raw| serde_json::from_str::<CatalogStateFile>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_catalog_state(paths: &AppPaths, state: &CatalogStateFile) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    write_file_atomic(&paths.catalog_state_file(), json.as_bytes())
}

/// Загружает кэшированный `registry.json` с диска (если есть).
pub fn load_cached_registry(paths: &AppPaths) -> Option<CatalogRegistry> {
    let raw = fs::read_to_string(paths.catalog_cache_file()).ok()?;
    let cache: CatalogHttpCache = serde_json::from_str(&raw).ok()?;
    if cache.registry.schema_version != CATALOG_SCHEMA_VERSION {
        return None;
    }
    Some(cache.registry)
}

fn load_bundled_registry(paths: &AppPaths) -> Option<CatalogRegistry> {
    let bundled = paths
        .resource_dir
        .join("data")
        .join("catalog")
        .join("registry.json");
    let raw = fs::read_to_string(&bundled).ok()?;
    parse_and_validate_registry(&raw).ok()
}

/// Загружает `registry.json` по HTTP с поддержкой `ETag` / `If-Modified-Since`,
/// подтягивает свежие апстрим-релизы внешних бинарников и сохраняет локальный кэш.
pub async fn fetch_catalog_registry(
    paths: &AppPaths,
    registry_url_override: &str,
    force_refresh: bool,
) -> Result<CatalogFetchOutcome> {
    let registry_url = resolve_catalog_url(registry_url_override)?;
    let cache_path = paths.catalog_cache_file();
    let prev_cache: Option<CatalogHttpCache> = fs::read_to_string(&cache_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let client = build_http_client(Duration::from_secs(20))?;
    let mut req = client.get(&registry_url);
    if !force_refresh {
        if let Some(ref prev) = prev_cache {
            if let Some(ref tag) = prev.etag {
                req = req.header(reqwest::header::IF_NONE_MATCH, tag);
            }
            if let Some(ref lm) = prev.last_modified {
                req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
            }
        }
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            if let Some(prev) = prev_cache {
                warn!("Catalog offline fallback to cache: {err}");
                return Ok(CatalogFetchOutcome {
                    registry: prev.registry,
                    from_cache: true,
                    not_modified: false,
                });
            }
            if let Some(mut bundled) = load_bundled_registry(paths) {
                warn!("Catalog offline fallback to bundled registry.json: {err}");
                let _ = enrich_registry_with_upstreams(&mut bundled).await;
                return Ok(CatalogFetchOutcome {
                    registry: bundled,
                    from_cache: true,
                    not_modified: false,
                });
            }
            return Err(err).context("Не удалось загрузить каталог и нет локального кэша");
        }
    };

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(mut prev) = prev_cache {
            let enriched = enrich_registry_with_upstreams(&mut prev.registry).await;
            if enriched > 0 {
                if let Ok(json) = serde_json::to_string_pretty(&prev) {
                    let _ = write_file_atomic(&cache_path, json.as_bytes());
                }
            }
            return Ok(CatalogFetchOutcome {
                registry: prev.registry,
                from_cache: true,
                not_modified: enriched == 0,
            });
        }
    }

    let resp = match resp.error_for_status() {
        Ok(r) => r,
        Err(err) => {
            if let Some(prev) = prev_cache {
                warn!("Catalog HTTP error fallback to cache: {err}");
                return Ok(CatalogFetchOutcome {
                    registry: prev.registry,
                    from_cache: true,
                    not_modified: false,
                });
            }
            if let Some(mut bundled) = load_bundled_registry(paths) {
                warn!("Catalog HTTP error fallback to bundled registry.json: {err}");
                let _ = enrich_registry_with_upstreams(&mut bundled).await;
                return Ok(CatalogFetchOutcome {
                    registry: bundled,
                    from_cache: true,
                    not_modified: false,
                });
            }
            return Err(err).context("Сервер каталога вернул ошибку HTTP");
        }
    };
    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let last_modified = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let bytes = read_response_bytes_capped(resp, MAX_REGISTRY_JSON_BYTES, "registry.json").await?;
    let raw_str = String::from_utf8_lossy(&bytes);
    let mut registry = parse_and_validate_registry(&raw_str)?;
    let _ = enrich_registry_with_upstreams(&mut registry).await;

    let cache = CatalogHttpCache {
        etag,
        last_modified,
        registry: registry.clone(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&cache) {
        let _ = write_file_atomic(&cache_path, json.as_bytes());
    }

    Ok(CatalogFetchOutcome {
        registry,
        from_cache: false,
        not_modified: false,
    })
}

fn resolve_target_from_rel(
    paths: &AppPaths,
    kind: CatalogKind,
    install_rel_path: &str,
) -> Result<PathBuf> {
    let rel = validate_catalog_target_rel_path(kind, install_rel_path)?;
    match kind {
        CatalogKind::Plugin => {
            let name = rel
                .file_name()
                .ok_or_else(|| anyhow!("Некорректный путь плагина"))?;
            Ok(paths.plugins_dir.join(name))
        }
        CatalogKind::Skin => {
            let name = rel
                .file_name()
                .ok_or_else(|| anyhow!("Некорректный путь скина"))?;
            Ok(paths.user_themes_dir.join(name))
        }
        CatalogKind::Binary => {
            if let Ok(stripped) = rel.strip_prefix("assets") {
                Ok(paths.assets_dir.join(stripped))
            } else if let Ok(stripped) = rel.strip_prefix("plugins") {
                Ok(paths.plugins_dir.join(stripped))
            } else {
                bail!("Некорректный путь бинарника: '{install_rel_path}'");
            }
        }
    }
}

/// Разрешает реальный целевой путь установки элемента каталога с учётом `AppPaths`.
pub fn resolve_catalog_target_path(paths: &AppPaths, entry: &CatalogEntry) -> Result<PathBuf> {
    resolve_target_from_rel(paths, entry.kind, &entry.install_rel_path)
}

fn extract_toml_top_level_version(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != "version" {
            continue;
        }
        let val = val.trim();
        let quote = val.chars().next()?;
        if quote == '"' || quote == '\'' {
            let inner = val.get(1..)?.split(quote).next()?.trim();
            if !inner.is_empty() {
                return Some(inner.to_string());
            }
        }
    }
    None
}

fn extract_skin_json_version(raw: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    val.get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Проверяет реальное присутствие элемента на диске (включая предустановленные или добавленные вручную).
/// Возвращает `Some(optional_version)` если элемент найден на диске, и `None` если отсутствует.
fn detect_on_disk(paths: &AppPaths, entry: &CatalogEntry) -> Option<Option<String>> {
    let target = resolve_catalog_target_path(paths, entry).ok()?;
    match entry.kind {
        CatalogKind::Plugin => {
            let manifest = target.join("plugin.toml");
            if !manifest.is_file() {
                return None;
            }
            let ver = fs::read_to_string(&manifest)
                .ok()
                .and_then(|raw| extract_toml_top_level_version(&raw));
            Some(ver)
        }
        CatalogKind::Skin => {
            let manifest = target.join("theme.json");
            if !manifest.is_file() {
                return None;
            }
            let ver = fs::read_to_string(&manifest)
                .ok()
                .and_then(|raw| extract_skin_json_version(&raw));
            Some(ver)
        }
        CatalogKind::Binary => {
            if target.is_file() {
                Some(None)
            } else {
                None
            }
        }
    }
}

/// Строит плоский список элементов каталога с учётом `opvs_catalog_state.json`,
/// фактического наличия файлов на диске и проверки зависимостей.
pub fn build_catalog_view(
    paths: &AppPaths,
    registry: &CatalogRegistry,
    state: &CatalogStateFile,
    current_opvs_version: &str,
) -> Vec<CatalogViewItem> {
    let mut present_ids: HashSet<String> = HashSet::new();
    let mut resolved: Vec<(
        &CatalogEntry,
        Option<InstalledCatalogEntry>,
        CatalogItemStatus,
    )> = Vec::with_capacity(registry.items.len());

    for entry in &registry.items {
        let compatible = meets_min_version(current_opvs_version, &entry.min_opvs_version);
        let disk_probe = detect_on_disk(paths, entry);
        let state_entry = state.entries.get(&entry.id);

        let (installed, status) = match disk_probe {
            None => {
                // Файла/папки физически нет на диске (даже если когда-то была запись в state)
                let st = if compatible {
                    CatalogItemStatus::NotInstalled
                } else {
                    CatalogItemStatus::Incompatible
                };
                (None, st)
            }
            Some(disk_ver) => {
                present_ids.insert(entry.id.clone());
                let effective = match state_entry {
                    Some(prev) => {
                        let mut merged = prev.clone();
                        if let Some(ref dv) = disk_ver {
                            merged.version = dv.clone();
                        }
                        merged
                    }
                    None => InstalledCatalogEntry {
                        id: entry.id.clone(),
                        kind: entry.kind,
                        version: disk_ver.unwrap_or_default(),
                        sha256: String::new(),
                        install_rel_path: entry.install_rel_path.clone(),
                        installed_at_epoch: 0,
                    },
                };

                let st = if !compatible {
                    CatalogItemStatus::Incompatible
                } else if !effective.version.is_empty()
                    && is_newer_catalog_version(&effective.version, &entry.version)
                {
                    CatalogItemStatus::UpdateAvailable
                } else {
                    CatalogItemStatus::Installed
                };
                (Some(effective), st)
            }
        };

        resolved.push((entry, installed, status));
    }

    // Сохраняем в списке присутствующих и прочие записи из state, которых нет в текущем registry
    let reg_ids: HashSet<&str> = registry.items.iter().map(|i| i.id.as_str()).collect();
    for (id, inst) in &state.entries {
        if !reg_ids.contains(id.as_str()) {
            if let Ok(target) = resolve_target_from_rel(paths, inst.kind, &inst.install_rel_path) {
                if target.exists() {
                    present_ids.insert(id.clone());
                }
            }
        }
    }

    resolved
        .into_iter()
        .map(|(entry, installed, status)| {
            let missing_deps = entry
                .depends_on
                .iter()
                .filter(|dep| !present_ids.contains(*dep))
                .cloned()
                .collect();

            CatalogViewItem {
                entry: entry.clone(),
                installed,
                status,
                missing_deps,
            }
        })
        .collect()
}

/// Скачивает, проверяет SHA-256 и атомарно устанавливает/обновляет элемент каталога.
/// Для элементов с `upstream_github` при необходимости запрашивает свежий релиз и его SHA-256.
pub async fn install_catalog_item<F>(
    paths: &AppPaths,
    entry: &CatalogEntry,
    current_opvs_version: &str,
    now_epoch_secs: u64,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<CatalogInstallReport>
where
    F: FnMut(DownloadProgress),
{
    if !meets_min_version(current_opvs_version, &entry.min_opvs_version) {
        bail!(
            "Элемент '{}' требует OPVS >= {} (текущая: {})",
            entry.id,
            entry.min_opvs_version,
            current_opvs_version
        );
    }

    let resolved_entry = if let Some(ref spec) = entry.upstream_github {
        if entry.url.trim().is_empty() || is_placeholder_sha256(&entry.sha256) {
            let api_client = build_http_client(Duration::from_secs(20))?;
            let api_url = upstream_release_api_url(spec);
            resolve_upstream_github_entry_from_url(&api_client, &api_url, entry).await?
        } else {
            entry.clone()
        }
    } else {
        entry.clone()
    };

    if is_placeholder_sha256(&resolved_entry.sha256) {
        bail!(
            "Пакет '{}' ещё не опубликован (отсутствует контрольная сумма SHA-256)",
            resolved_entry.id
        );
    }
    let expected_sha = normalize_sha256_hex(&resolved_entry.sha256).ok_or_else(|| {
        anyhow!(
            "Некорректный SHA-256 в каталоге для '{}'",
            resolved_entry.id
        )
    })?;
    let target_path = resolve_catalog_target_path(paths, &resolved_entry)?;

    let dl_dir = paths.updates_dir().join("catalog_downloads");
    fs::create_dir_all(&dl_dir)?;
    let ext = match resolved_entry.format {
        CatalogPackageFormat::Zip => "zip",
        CatalogPackageFormat::Exe => "exe",
    };
    let safe_id = validate_catalog_id(&resolved_entry.id)?;
    let safe_version = validate_safe_filename_segment(&resolved_entry.version, "версии пакета")?;
    let archive_path = dl_dir.join(format!("{safe_id}-{safe_version}.{ext}"));

    let client = build_download_client(Duration::from_secs(DOWNLOAD_READ_TIMEOUT_SECS))?;
    let max_bytes = if resolved_entry.size_bytes > 0 {
        resolved_entry
            .size_bytes
            .saturating_mul(2)
            .max(16 * 1024 * 1024)
    } else {
        MAX_ARCHIVE_BYTES
    };
    let dl = download_to_file(
        &client,
        &resolved_entry.url,
        &archive_path,
        &DownloadOptions {
            max_bytes,
            expected_sha256: Some(expected_sha),
            timeout: Duration::from_secs(DOWNLOAD_MAX_TOTAL_SECS),
        },
        cancel,
        on_progress,
    )
    .await?;

    let report = install_verified_catalog_archive(
        paths,
        &resolved_entry,
        &dl.path,
        &target_path,
        now_epoch_secs,
    )?;
    let _ = fs::remove_file(&archive_path);
    Ok(report)
}

fn replace_binary_file(src: &Path, target_path: &Path) -> Result<()> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.opvs_tmp",
        target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bin")
    );
    let tmp_path = target_path.with_file_name(tmp_name);
    let _ = fs::remove_file(&tmp_path);
    fs::copy(src, &tmp_path)?;
    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("Не удалось заменить бинарник {}", target_path.display()));
    }
    Ok(())
}

fn find_file_recursive(root: &Path, target_name: &str) -> Result<Option<PathBuf>> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, target_name)? {
                return Ok(Some(found));
            }
        } else if path.is_file()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Проверяет, нужно ли оберегать пользовательский файл/папку внутри директории элемента Каталога
/// при его обновлении (`storage.json` и `bin/**` у плагинов).
fn should_preserve_catalog_rel_path(kind: CatalogKind, rel_path: &Path) -> bool {
    if kind != CatalogKind::Plugin {
        return false;
    }
    let first = rel_path.components().find_map(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    });
    matches!(first.as_deref(), Some("storage.json" | "bin"))
}

fn collect_relative_files(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_relative_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .map(Path::to_path_buf)
                .context("Ошибка вычисления относительного пути")?;
            out.push(rel);
        }
    }
    Ok(())
}

fn prune_empty_unpreserved_dirs(root: &Path, cur: &Path, kind: CatalogKind) {
    let Ok(rd) = fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            if should_preserve_catalog_rel_path(kind, rel) {
                continue;
            }
        }
        prune_empty_unpreserved_dirs(root, &path, kind);
        let _ = fs::remove_dir(&path);
    }
}

/// Устанавливает/обновляет директорию плагина или скина с сохранением пользовательских файлов
/// (`storage.json`, `bin/**` для плагинов) и полным откатом при сбое.
fn apply_catalog_dir_update(
    source_root: &Path,
    target_path: &Path,
    backup_dir: &Path,
    kind: CatalogKind,
) -> Result<()> {
    let mut src_files = Vec::new();
    collect_relative_files(source_root, source_root, &mut src_files)?;
    src_files.sort();
    if src_files.is_empty() {
        bail!("Распакованный архив пуст: {}", source_root.display());
    }

    let _ = fs::remove_dir_all(backup_dir);
    let target_existed = target_path.exists();
    let mut backed_up: Vec<PathBuf> = Vec::new();
    let mut written_files: Vec<PathBuf> = Vec::new();

    let res: Result<()> = (|| {
        if target_existed {
            let mut existing_files = Vec::new();
            collect_relative_files(target_path, target_path, &mut existing_files)?;
            existing_files.sort();

            for rel in &existing_files {
                if should_preserve_catalog_rel_path(kind, rel) {
                    continue;
                }
                let src = target_path.join(rel);
                let bak = backup_dir.join(rel);
                if let Some(parent) = bak.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&src, &bak)?;
                backed_up.push(rel.clone());
            }

            for rel in &backed_up {
                fs::remove_file(target_path.join(rel))?;
            }
            prune_empty_unpreserved_dirs(target_path, target_path, kind);
        }

        fs::create_dir_all(target_path)?;
        for rel in &src_files {
            let dst = target_path.join(rel);
            if dst.exists() && should_preserve_catalog_rel_path(kind, rel) {
                continue;
            }
            if dst.is_dir() {
                bail!(
                    "Невозможно перезаписать директорию файлом: {}",
                    dst.display()
                );
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(source_root.join(rel), &dst)?;
            written_files.push(rel.clone());
        }
        Ok(())
    })();

    if let Err(err) = res {
        warn!(
            error = %err,
            target = %target_path.display(),
            "Catalog directory update failed; rolling back"
        );
        for rel in written_files.iter().rev() {
            let _ = fs::remove_file(target_path.join(rel));
        }
        for rel in backed_up.iter().rev() {
            let bak = backup_dir.join(rel);
            let dst = target_path.join(rel);
            if bak.is_file() {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::copy(&bak, &dst);
            }
        }
        if !target_existed {
            let _ = fs::remove_dir_all(target_path);
        }
        let _ = fs::remove_dir_all(backup_dir);
        return Err(err);
    }

    let _ = fs::remove_dir_all(backup_dir);
    Ok(())
}

/// Устанавливает уже скачанный и проверенный по SHA-256 архив/бинарник каталога.
pub fn install_verified_catalog_archive(
    paths: &AppPaths,
    entry: &CatalogEntry,
    archive_path: &Path,
    target_path: &Path,
    now_epoch_secs: u64,
) -> Result<CatalogInstallReport> {
    if is_placeholder_sha256(&entry.sha256) {
        bail!(
            "Пакет '{}' ещё не опубликован (отсутствует контрольная сумма SHA-256)",
            entry.id
        );
    }
    let actual_sha = sha256_file(archive_path)?;
    if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
        bail!(
            "SHA-256 не совпал для '{}' (ожидалось {}, получено {actual_sha})",
            entry.id,
            entry.sha256
        );
    }

    let mut state = load_catalog_state(paths);
    let replaced_existing = target_path.exists() || state.entries.contains_key(&entry.id);

    match entry.format {
        CatalogPackageFormat::Exe => {
            replace_binary_file(archive_path, target_path)?;
        }
        CatalogPackageFormat::Zip => {
            let staging = paths.updates_staging_dir().join(format!(
                "catalog_{}_{}",
                entry.id,
                std::process::id()
            ));
            if staging.exists() {
                let _ = fs::remove_dir_all(&staging);
            }
            let max_unpacked = if entry.kind == CatalogKind::Binary {
                MAX_BINARY_UNPACKED_BYTES
            } else {
                DEFAULT_MAX_UNPACKED_BYTES
            };
            if let Err(err) = extract_zip_file_safe(archive_path, &staging, max_unpacked) {
                let _ = fs::remove_dir_all(&staging);
                return Err(err);
            }

            if entry.kind == CatalogKind::Binary {
                let wanted_name = if !entry.executable_name.trim().is_empty() {
                    entry.executable_name.trim().to_string()
                } else {
                    target_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| anyhow!("Не удалось определить имя бинарника"))?
                        .to_string()
                };
                let found = find_file_recursive(&staging, &wanted_name)?;
                let Some(bin_src) = found else {
                    let _ = fs::remove_dir_all(&staging);
                    bail!("В ZIP-архиве '{}' не найден файл '{wanted_name}'", entry.id);
                };
                let replace_res = (|| -> Result<()> {
                    replace_binary_file(&bin_src, target_path)?;
                    // Для FFmpeg подхватываем соседний ffprobe.exe из того же каталога архива
                    if wanted_name.eq_ignore_ascii_case("ffmpeg.exe") {
                        if let (Some(src_dir), Some(dst_dir)) =
                            (bin_src.parent(), target_path.parent())
                        {
                            let probe_src = src_dir.join("ffprobe.exe");
                            if probe_src.is_file() {
                                let _ =
                                    replace_binary_file(&probe_src, &dst_dir.join("ffprobe.exe"));
                            }
                        }
                    }
                    Ok(())
                })();
                let _ = fs::remove_dir_all(&staging);
                replace_res?;
            } else {
                let source_root = match resolve_extracted_root(&staging, entry.kind) {
                    Ok(root) => root,
                    Err(err) => {
                        let _ = fs::remove_dir_all(&staging);
                        return Err(err);
                    }
                };
                let backup_dir = paths
                    .updates_rollback_dir()
                    .join(format!("catalog_{}", entry.id));
                let apply_res =
                    apply_catalog_dir_update(&source_root, target_path, &backup_dir, entry.kind);
                let _ = fs::remove_dir_all(&staging);
                apply_res?;
            }
        }
    }

    state.entries.insert(
        entry.id.clone(),
        InstalledCatalogEntry {
            id: entry.id.clone(),
            kind: entry.kind,
            version: entry.version.clone(),
            sha256: actual_sha.clone(),
            install_rel_path: entry.install_rel_path.clone(),
            installed_at_epoch: now_epoch_secs,
        },
    );
    save_catalog_state(paths, &state)?;

    info!(
        id = %entry.id,
        kind = entry.kind.as_str(),
        version = %entry.version,
        target = %target_path.display(),
        "Catalog item installed"
    );

    Ok(CatalogInstallReport {
        id: entry.id.clone(),
        kind: entry.kind,
        version: entry.version.clone(),
        sha256: actual_sha,
        install_path: target_path.to_path_buf(),
        replaced_existing,
    })
}

fn resolve_extracted_root(staging: &Path, kind: CatalogKind) -> Result<PathBuf> {
    let expected_marker = match kind {
        CatalogKind::Plugin => "plugin.toml",
        CatalogKind::Skin => "theme.json",
        CatalogKind::Binary => return Ok(staging.to_path_buf()),
    };
    if staging.join(expected_marker).is_file() {
        return Ok(staging.to_path_buf());
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(staging)? {
        let p = entry?.path();
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if dirs.len() == 1 && dirs[0].join(expected_marker).is_file() {
        return Ok(dirs.remove(0));
    }
    bail!(
        "В архиве отсутствует обязательный файл '{expected_marker}' ({})",
        staging.display()
    );
}

/// Удаляет установленный элемент каталога (включая предустановленный на диске при переданном `fallback`)
/// и обновляет `opvs_catalog_state.json`.
pub fn uninstall_catalog_item(
    paths: &AppPaths,
    item_id: &str,
    fallback: Option<&CatalogEntry>,
) -> Result<bool> {
    let clean_id = validate_catalog_id(item_id)?;
    let mut state = load_catalog_state(paths);
    let (kind, install_rel_path, had_state) = match state.entries.remove(&clean_id) {
        Some(removed) => (removed.kind, removed.install_rel_path, true),
        None => match fallback.filter(|e| e.id.eq_ignore_ascii_case(&clean_id)) {
            Some(entry) => (entry.kind, entry.install_rel_path.clone(), false),
            None => return Ok(false),
        },
    };

    let target = resolve_target_from_rel(paths, kind, &install_rel_path)?;
    let mut removed_fs = false;
    if target.is_dir() {
        fs::remove_dir_all(&target)
            .with_context(|| format!("Не удалось удалить папку {}", target.display()))?;
        removed_fs = true;
    } else if target.is_file() {
        fs::remove_file(&target)
            .with_context(|| format!("Не удалось удалить файл {}", target.display()))?;
        if kind == CatalogKind::Binary
            && target
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("ffmpeg.exe"))
        {
            if let Some(dir) = target.parent() {
                let probe = dir.join("ffprobe.exe");
                if probe.is_file() {
                    let _ = fs::remove_file(&probe);
                }
            }
        }
        removed_fs = true;
    }

    if had_state {
        save_catalog_state(paths, &state)?;
    }
    Ok(had_state || removed_fs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::sha256_bytes;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use zip::write::SimpleFileOptions;

    fn temp_paths(tag: &str) -> (PathBuf, AppPaths) {
        let root =
            std::env::temp_dir().join(format!("opvs_catalog_test_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let app_dir = root.join("app");
        fs::create_dir_all(&app_dir).unwrap();
        let paths = AppPaths::resolve_with(&app_dir, None, None, None, true);
        paths.ensure_writable_dirs();
        (root, paths)
    }

    #[test]
    fn target_path_allowlist_accepts_safe_and_blocks_core_overrides() {
        assert_eq!(resolve_catalog_url("").unwrap(), DEFAULT_CATALOG_URL);
        assert!(resolve_catalog_url("http://evil.example/reg.json").is_err());

        assert!(validate_catalog_target_rel_path(CatalogKind::Plugin, "plugins/shikimori").is_ok());
        assert!(
            validate_catalog_target_rel_path(CatalogKind::Plugin, "plugins/../opvs.exe").is_err()
        );

        assert!(validate_catalog_target_rel_path(CatalogKind::Skin, "data/themes/nord").is_ok());
        assert!(
            validate_catalog_target_rel_path(CatalogKind::Skin, "data/themes/sub/nord").is_err()
        );

        assert!(validate_catalog_target_rel_path(
            CatalogKind::Binary,
            "plugins/yt-dlp/bin/ffmpeg.exe"
        )
        .is_ok());
        assert!(validate_catalog_target_rel_path(CatalogKind::Binary, "assets/yt-dlp.exe").is_ok());
        assert!(
            validate_catalog_target_rel_path(CatalogKind::Binary, "assets/libmpv-2.dll").is_err()
        );
        assert!(
            validate_catalog_target_rel_path(CatalogKind::Binary, "assets/opvs_icons.dll").is_err()
        );
        assert!(validate_catalog_target_rel_path(
            CatalogKind::Binary,
            "plugins/yt-dlp/bin/opvs.exe"
        )
        .is_err());
    }

    #[test]
    fn registry_validation_and_disk_detection_work_with_calver() {
        let (root, paths) = temp_paths("disk_detect");
        let sha = "a".repeat(64);
        let json = format!(
            r##"{{
                "schema_version": 1,
                "updated_at": "2026-12-24",
                "items": [
                    {{
                        "id": "yt-dlp",
                        "kind": "plugin",
                        "name": "yt-dlp",
                        "version": "0.2.0",
                        "min_opvs_version": "0.9.0-dev",
                        "format": "zip",
                        "url": "https://example.com/yt-dlp.zip",
                        "sha256": "{sha}",
                        "install_rel_path": "plugins/yt-dlp",
                        "depends_on": ["yt-dlp-bin"]
                    }},
                    {{
                        "id": "yt-dlp-bin",
                        "kind": "binary",
                        "name": "yt-dlp.exe",
                        "version": "2026.03.12",
                        "min_opvs_version": "0.9.0-dev",
                        "format": "exe",
                        "url": "https://example.com/yt-dlp.exe",
                        "sha256": "{sha}",
                        "install_rel_path": "assets/yt-dlp.exe"
                    }},
                    {{
                        "id": "emerald-glass",
                        "kind": "skin",
                        "name": "Emerald Glass",
                        "version": "1.0.0",
                        "min_opvs_version": "0.9.0-dev",
                        "format": "zip",
                        "url": "https://example.com/skin.zip",
                        "sha256": "{sha}",
                        "install_rel_path": "data/themes/emerald-glass"
                    }},
                    {{
                        "id": "future-pack",
                        "kind": "skin",
                        "name": "Future",
                        "version": "2.0.0",
                        "min_opvs_version": "2.0.0",
                        "format": "zip",
                        "url": "https://example.com/future.zip",
                        "sha256": "{sha}",
                        "install_rel_path": "data/themes/future"
                    }}
                ]
            }}"##
        );
        let reg = parse_and_validate_registry(&json).unwrap();
        assert_eq!(reg.items.len(), 4);

        let plug_dir = paths.plugins_dir.join("yt-dlp");
        fs::create_dir_all(&plug_dir).unwrap();
        fs::write(
            plug_dir.join("plugin.toml"),
            "id = \"yt-dlp\"\nname = \"yt-dlp\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(&paths.assets_dir).unwrap();
        fs::write(paths.assets_dir.join("yt-dlp.exe"), b"MZ").unwrap();

        let mut state = CatalogStateFile::default();
        state.entries.insert(
            "yt-dlp-bin".to_string(),
            InstalledCatalogEntry {
                id: "yt-dlp-bin".to_string(),
                kind: CatalogKind::Binary,
                version: "2026.03.05".to_string(),
                sha256: sha,
                install_rel_path: "assets/yt-dlp.exe".to_string(),
                installed_at_epoch: 100,
            },
        );
        let view = build_catalog_view(&paths, &reg, &state, "0.9.0-dev");

        assert_eq!(view[0].status, CatalogItemStatus::UpdateAvailable);
        assert!(view[0].missing_deps.is_empty());
        // CalVer с ведущими нулями (2026.03.05 -> 2026.03.12) корректно предлагает обновление
        assert_eq!(view[1].status, CatalogItemStatus::UpdateAvailable);
        assert_eq!(view[2].status, CatalogItemStatus::NotInstalled);
        assert_eq!(view[3].status, CatalogItemStatus::Incompatible);

        assert!(uninstall_catalog_item(&paths, "yt-dlp-bin", Some(&reg.items[1])).unwrap());
        assert!(!paths.assets_dir.join("yt-dlp.exe").exists());

        let view_after =
            build_catalog_view(&paths, &reg, &CatalogStateFile::default(), "0.9.0-dev");
        assert_eq!(view_after[1].status, CatalogItemStatus::NotInstalled);
        assert_eq!(view_after[0].missing_deps, vec!["yt-dlp-bin".to_string()]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn updating_plugin_preserves_storage_and_bin_and_rejects_missing_manifest() {
        let (root, paths) = temp_paths("preserve_plugin");

        // Существующий плагин с пользовательским storage.json, bin/ffmpeg.exe и устаревшим файлом
        let plug_dir = paths.plugins_dir.join("yt-dlp");
        fs::create_dir_all(plug_dir.join("bin")).unwrap();
        fs::write(
            plug_dir.join("plugin.toml"),
            "id = \"yt-dlp\"\nname = \"yt-dlp\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(plug_dir.join("init.lua"), b"-- v1").unwrap();
        fs::write(plug_dir.join("obsolete.lua"), b"-- remove me").unwrap();
        fs::write(plug_dir.join("storage.json"), b"{\"quality\":\"4k\"}").unwrap();
        fs::write(plug_dir.join("bin/ffmpeg.exe"), b"MZ-user-ffmpeg").unwrap();

        // Архив обновления 0.2.0 (намеренно включает дефолтный storage.json — не должен перезаписать пользовательский)
        let upd_zip = root.join("yt-dlp-0.2.0.zip");
        {
            let mut zw = zip::ZipWriter::new(fs::File::create(&upd_zip).unwrap());
            zw.start_file("yt-dlp/plugin.toml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"id = \"yt-dlp\"\nname = \"yt-dlp\"\nversion = \"0.2.0\"\n")
                .unwrap();
            zw.start_file("yt-dlp/init.lua", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"-- v2").unwrap();
            zw.start_file("yt-dlp/storage.json", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"{}").unwrap();
            zw.finish().unwrap();
        }
        let upd_entry = CatalogEntry {
            id: "yt-dlp".to_string(),
            kind: CatalogKind::Plugin,
            name: "yt-dlp".to_string(),
            version: "0.2.0".to_string(),
            format: CatalogPackageFormat::Zip,
            url: "https://example.com/yt-dlp-0.2.0.zip".to_string(),
            sha256: sha256_file(&upd_zip).unwrap(),
            install_rel_path: "plugins/yt-dlp".to_string(),
            ..CatalogEntry::default()
        };

        let target = resolve_catalog_target_path(&paths, &upd_entry).unwrap();
        let rep =
            install_verified_catalog_archive(&paths, &upd_entry, &upd_zip, &target, 999).unwrap();
        assert!(rep.replaced_existing);
        assert_eq!(fs::read(plug_dir.join("init.lua")).unwrap(), b"-- v2");
        assert!(!plug_dir.join("obsolete.lua").exists());
        assert_eq!(
            fs::read(plug_dir.join("storage.json")).unwrap(),
            b"{\"quality\":\"4k\"}"
        );
        assert_eq!(
            fs::read(plug_dir.join("bin/ffmpeg.exe")).unwrap(),
            b"MZ-user-ffmpeg"
        );

        // Битый ZIP без plugin.toml должен отклоняться БЕЗ повреждения установленного плагина
        let bad_zip = root.join("bad-plugin.zip");
        {
            let mut zw = zip::ZipWriter::new(fs::File::create(&bad_zip).unwrap());
            zw.start_file("init.lua", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"-- broken").unwrap();
            zw.finish().unwrap();
        }
        let mut bad_entry = upd_entry.clone();
        bad_entry.version = "0.3.0".to_string();
        bad_entry.sha256 = sha256_file(&bad_zip).unwrap();
        assert!(
            install_verified_catalog_archive(&paths, &bad_entry, &bad_zip, &target, 1000).is_err()
        );
        assert_eq!(fs::read(plug_dir.join("init.lua")).unwrap(), b"-- v2");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_verified_plugin_and_zipped_binary_and_uninstall() {
        let (root, paths) = temp_paths("plugin_bin");

        // 1. Плагин из ZIP
        let zip_path = root.join("shikimori.zip");
        {
            let mut zw = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
            zw.start_file("shikimori/plugin.toml", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"id = \"shikimori\"\nname = \"Shikimori\"\nversion = \"1.0.0\"\n")
                .unwrap();
            zw.start_file("shikimori/init.lua", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"return {}").unwrap();
            zw.finish().unwrap();
        }
        let sha = sha256_file(&zip_path).unwrap();
        let entry = CatalogEntry {
            id: "shikimori".to_string(),
            kind: CatalogKind::Plugin,
            name: "Shikimori".to_string(),
            version: "1.0.0".to_string(),
            format: CatalogPackageFormat::Zip,
            url: "https://example.com/shikimori.zip".to_string(),
            sha256: sha,
            install_rel_path: "plugins/shikimori".to_string(),
            ..CatalogEntry::default()
        };

        let target = resolve_catalog_target_path(&paths, &entry).unwrap();
        let rep =
            install_verified_catalog_archive(&paths, &entry, &zip_path, &target, 12345).unwrap();
        assert!(!rep.replaced_existing);
        assert!(paths.plugins_dir.join("shikimori/plugin.toml").is_file());
        assert_eq!(
            load_catalog_state(&paths).entries["shikimori"].version,
            "1.0.0"
        );

        // 2. Бинарник (ffmpeg.exe + соседний ffprobe.exe), упакованный внутри подпапки ZIP
        let bin_zip = root.join("ffmpeg.zip");
        {
            let mut zw = zip::ZipWriter::new(fs::File::create(&bin_zip).unwrap());
            zw.start_file("ffmpeg-7.1/bin/ffmpeg.exe", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"MZ-fake-ffmpeg").unwrap();
            zw.start_file("ffmpeg-7.1/bin/ffprobe.exe", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"MZ-fake-ffprobe").unwrap();
            zw.finish().unwrap();
        }
        let bin_sha = sha256_file(&bin_zip).unwrap();
        let bin_entry = CatalogEntry {
            id: "ffmpeg-bin".to_string(),
            kind: CatalogKind::Binary,
            name: "FFmpeg (yt-dlp)".to_string(),
            version: "2026.12.20".to_string(),
            format: CatalogPackageFormat::Zip,
            url: "https://example.com/ffmpeg.zip".to_string(),
            sha256: bin_sha,
            install_rel_path: "plugins/yt-dlp/bin/ffmpeg.exe".to_string(),
            executable_name: "ffmpeg.exe".to_string(),
            ..CatalogEntry::default()
        };
        let bin_target = resolve_catalog_target_path(&paths, &bin_entry).unwrap();
        let probe_target = bin_target.parent().unwrap().join("ffprobe.exe");
        install_verified_catalog_archive(&paths, &bin_entry, &bin_zip, &bin_target, 12346).unwrap();
        assert!(bin_target.is_file());
        assert_eq!(fs::read(&bin_target).unwrap(), b"MZ-fake-ffmpeg");
        assert!(probe_target.is_file());
        assert_eq!(fs::read(&probe_target).unwrap(), b"MZ-fake-ffprobe");

        // 3. Неверный SHA-256 и нулевая заглушка отклоняются
        let mut bad_entry = entry.clone();
        bad_entry.sha256 = sha256_bytes(b"wrong");
        assert!(
            install_verified_catalog_archive(&paths, &bad_entry, &zip_path, &target, 12347)
                .is_err()
        );
        let mut zero_entry = entry.clone();
        zero_entry.sha256 = ZERO_SHA256.to_string();
        assert!(
            install_verified_catalog_archive(&paths, &zero_entry, &zip_path, &target, 12348)
                .is_err()
        );

        // 4. Удаление плагина и бинарника (включая ffprobe.exe)
        assert!(uninstall_catalog_item(&paths, "shikimori", None).unwrap());
        assert!(!paths.plugins_dir.join("shikimori").exists());
        assert!(uninstall_catalog_item(&paths, "ffmpeg-bin", None).unwrap());
        assert!(!bin_target.exists());
        assert!(!probe_target.exists());
        assert!(load_catalog_state(&paths).entries.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn upstream_github_resolver_reads_sums_file_and_digest_and_calver() {
        let yt_sha = "4".repeat(64);
        let ff_sha = "7".repeat(64);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let yt_json = format!(
            r#"{{
                "tag_name": "2026.12.20",
                "published_at": "2026-12-20T10:00:00Z",
                "assets": [
                    {{
                        "name": "yt-dlp.exe",
                        "browser_download_url": "{base}/dl/yt-dlp.exe",
                        "size": 22600000
                    }},
                    {{
                        "name": "SHA2-256SUMS",
                        "browser_download_url": "{base}/dl/SHA2-256SUMS",
                        "size": 128
                    }}
                ]
            }}"#
        );
        let yt_sums = format!("{yt_sha}  yt-dlp.exe\n");

        let ff_json = format!(
            r#"{{
                "tag_name": "latest",
                "published_at": "2024-01-01T00:00:00Z",
                "assets": [
                    {{
                        "name": "ffmpeg-master-latest-win64-gpl.zip",
                        "browser_download_url": "{base}/dl/ffmpeg.zip",
                        "size": 145000000,
                        "digest": "sha256:{ff_sha}",
                        "updated_at": "2026-12-25T05:30:00Z"
                    }}
                ]
            }}"#
        );

        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (ct, body) = match path {
                    "/yt" => ("application/json", yt_json.as_str()),
                    "/dl/SHA2-256SUMS" => ("text/plain", yt_sums.as_str()),
                    "/ff" => ("application/json", ff_json.as_str()),
                    _ => ("text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let client = build_http_client(Duration::from_secs(5)).unwrap();

        let yt_entry = CatalogEntry {
            id: "yt-dlp-bin".into(),
            kind: CatalogKind::Binary,
            name: "yt-dlp.exe".into(),
            version: "latest".into(),
            format: CatalogPackageFormat::Exe,
            install_rel_path: "assets/yt-dlp.exe".into(),
            upstream_github: Some(UpstreamGitHubRelease {
                repo: "yt-dlp/yt-dlp".into(),
                release_tag: "latest".into(),
                asset_name: "yt-dlp.exe".into(),
                checksum_asset: "SHA2-256SUMS".into(),
            }),
            ..CatalogEntry::default()
        };
        let yt_resolved =
            resolve_upstream_github_entry_from_url(&client, &format!("{base}/yt"), &yt_entry)
                .await
                .unwrap();
        assert_eq!(yt_resolved.version, "2026.12.20");
        assert_eq!(yt_resolved.sha256, yt_sha);
        assert_eq!(yt_resolved.size_bytes, 22_600_000);
        assert_eq!(yt_resolved.url, format!("{base}/dl/yt-dlp.exe"));

        let ff_entry = CatalogEntry {
            id: "ffmpeg-ytdlp".into(),
            kind: CatalogKind::Binary,
            name: "FFmpeg".into(),
            version: "latest".into(),
            format: CatalogPackageFormat::Zip,
            install_rel_path: "plugins/yt-dlp/bin/ffmpeg.exe".into(),
            executable_name: "ffmpeg.exe".into(),
            upstream_github: Some(UpstreamGitHubRelease {
                repo: "yt-dlp/FFmpeg-Builds".into(),
                release_tag: "latest".into(),
                asset_name: "ffmpeg-master-latest-win64-gpl.zip".into(),
                checksum_asset: "checksums.sha256".into(),
            }),
            ..CatalogEntry::default()
        };
        let ff_resolved =
            resolve_upstream_github_entry_from_url(&client, &format!("{base}/ff"), &ff_entry)
                .await
                .unwrap();
        assert_eq!(ff_resolved.version, "2026.12.25");
        assert_eq!(ff_resolved.sha256, ff_sha);
        assert_eq!(ff_resolved.size_bytes, 145_000_000);

        let _ = srv.join();
    }

    #[tokio::test]
    async fn fetch_catalog_registry_supports_etag_304_and_offline_cache_fallback() {
        let (root, paths) = temp_paths("http_cache");
        let sha = "c".repeat(64);
        let body = format!(
            r##"{{
                "schema_version": 1,
                "updated_at": "2026-12-24",
                "items": [
                    {{
                        "id": "demo-skin",
                        "kind": "skin",
                        "name": "Demo Skin",
                        "version": "1.0.0",
                        "format": "zip",
                        "url": "https://example.com/demo-skin.zip",
                        "sha256": "{sha}",
                        "install_rel_path": "data/themes/demo-skin"
                    }}
                ]
            }}"##
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/registry.json");

        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let resp = if req.contains("if-none-match: \"cat-v1\"") {
                    "HTTP/1.1 304 Not Modified\r\nETag: \"cat-v1\"\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"cat-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let first = fetch_catalog_registry(&paths, &url, false).await.unwrap();
        assert!(!first.from_cache);
        assert!(!first.not_modified);
        assert_eq!(first.registry.items.len(), 1);
        assert!(load_cached_registry(&paths).is_some());

        let second = fetch_catalog_registry(&paths, &url, false).await.unwrap();
        assert!(second.from_cache);
        assert!(second.not_modified);
        assert_eq!(second.registry.items.len(), 1);

        let _ = srv.join();

        let offline = fetch_catalog_registry(&paths, &url, false).await.unwrap();
        assert!(offline.from_cache);
        assert!(!offline.not_modified);
        assert_eq!(offline.registry.items.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bundled_registry_json_passes_schema_and_allowlist_validation() {
        let raw = include_str!("../../../data/catalog/registry.json");
        let reg = parse_and_validate_registry(raw).expect("bundled registry.json must be valid");
        assert_eq!(reg.schema_version, CATALOG_SCHEMA_VERSION);
        assert!(reg.items.iter().any(|i| i.id == "yt-dlp"));
        assert!(reg.items.iter().any(|i| i.id == "yt-dlp-bin"));
        assert!(reg.items.iter().any(|i| i.id == "ffmpeg-ytdlp"));
    }
}
