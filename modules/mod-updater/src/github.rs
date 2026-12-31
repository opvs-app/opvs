use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use opvs_core::config::UpdateChannel;
use opvs_core::paths::StorageMode;
use serde::Deserialize;

use crate::download::{
    build_http_client, is_allowed_download_url, normalize_sha256_hex, read_response_bytes_capped,
    validate_safe_filename_segment,
};
use crate::version::SemVer;

/// Официальный репозиторий релизов OPVS по умолчанию (переопределяется в `updates.github_repo`).
pub const DEFAULT_GITHUB_REPO: &str = "opvs-app/opvs";
const MAX_RELEASES_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_SHA256SUMS_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateArtifactKind {
    PortableZip,
    InstallerExe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAssetInfo {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    pub sha256: String,
    pub kind: UpdateArtifactKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseUpdate {
    pub version: String,
    pub tag_name: String,
    pub name: String,
    pub notes: String,
    pub html_url: String,
    pub published_at: String,
    pub prerelease: bool,
    pub asset: ReleaseAssetInfo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current_version: String,
        latest_version: Option<String>,
    },
    Available(ReleaseUpdate),
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Проверяет корректность строки `owner/repo` для подстановки в GitHub API URL.
pub fn normalize_github_repo(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let candidate = if trimmed.is_empty() {
        DEFAULT_GITHUB_REPO
    } else {
        trimmed
    };
    let Some((owner, repo)) = candidate.split_once('/') else {
        bail!("Неверный формат GitHub-репозитория (ожидается owner/repo): {candidate}");
    };
    if repo.contains('/') {
        bail!("Неверный формат GitHub-репозитория (лишний «/»): {candidate}");
    }
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s != "."
            && s != ".."
            && !s.contains("..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(repo) {
        bail!("Недопустимые символы в имени GitHub-репозитория: {candidate}");
    }
    Ok(format!("{owner}/{repo}"))
}

/// Разбирает файл контрольных сумм `SHA256SUMS.txt` (`<sha256>  <filename>` или `<sha256> *<filename>`).
/// Ключи приводятся к имени файла в нижнем регистре (без префиксов пути).
pub fn parse_sha256sums(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut split = trimmed.splitn(2, char::is_whitespace);
        let Some(hash_raw) = split.next() else {
            continue;
        };
        let Some(rest) = split.next() else {
            continue;
        };
        let Some(hash) = normalize_sha256_hex(hash_raw) else {
            continue;
        };
        let file_raw = rest.trim().trim_start_matches('*').trim();
        let file_name = file_raw
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(file_raw)
            .trim();
        if !file_name.is_empty() {
            map.insert(file_name.to_ascii_lowercase(), hash);
        }
    }
    map
}

fn find_sha256sums_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    assets.iter().find(|a| {
        let low = a.name.trim().to_ascii_lowercase();
        low == "sha256sums.txt" || low == "sha256sums"
    })
}

fn is_portable_zip_name(name_lower: &str) -> bool {
    name_lower.ends_with(".zip") && name_lower.contains("portable") && name_lower.contains("win64")
}

fn is_installer_exe_name(name_lower: &str) -> bool {
    name_lower.ends_with(".exe") && name_lower.contains("setup")
}

fn select_release_asset(
    assets: &[GhAsset],
    mode: StorageMode,
) -> Option<(&GhAsset, UpdateArtifactKind)> {
    let find_portable = || {
        assets
            .iter()
            .find(|a| is_portable_zip_name(&a.name.trim().to_ascii_lowercase()))
            .map(|a| (a, UpdateArtifactKind::PortableZip))
    };
    let find_installer = || {
        assets
            .iter()
            .find(|a| is_installer_exe_name(&a.name.trim().to_ascii_lowercase()))
            .map(|a| (a, UpdateArtifactKind::InstallerExe))
    };

    match mode {
        StorageMode::Portable => find_portable(),
        StorageMode::Installed => find_installer(),
        // В Dev-режиме автообновление только показывает доступность релиза, не перезаписывая target/
        StorageMode::Dev => find_portable().or_else(find_installer),
    }
}

/// Проверяет наличие обновлений OPVS в GitHub Releases для заданного репозитория (`owner/repo`).
pub async fn check_github_releases(
    repo_override: &str,
    current_version: &str,
    channel: UpdateChannel,
    mode: StorageMode,
) -> Result<UpdateCheckOutcome> {
    let repo = normalize_github_repo(repo_override)?;
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=15");
    let client = build_http_client(Duration::from_secs(20))?;
    check_github_releases_from_url(&client, &url, current_version, channel, mode).await
}

/// Проверяет релизы по явному API URL (используется и в проде, и в интеграционных тестах).
pub async fn check_github_releases_from_url(
    client: &reqwest::Client,
    releases_api_url: &str,
    current_version: &str,
    channel: UpdateChannel,
    mode: StorageMode,
) -> Result<UpdateCheckOutcome> {
    if !is_allowed_download_url(releases_api_url) {
        bail!("Недопустимый URL GitHub API: {releases_api_url}");
    }
    let current_sv = SemVer::parse(current_version)
        .ok_or_else(|| anyhow!("Не удалось разобрать текущую версию OPVS: {current_version}"))?;

    let resp = client
        .get(releases_api_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .context("Ошибка подключения к GitHub Releases")?;

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        bail!("Релизы OPVS не найдены (HTTP 404)");
    }
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        bail!(
            "Превышен лимит запросов GitHub API (HTTP {}), попробуй позже",
            status.as_u16()
        );
    }
    if !status.is_success() {
        bail!("GitHub Releases вернул ошибку HTTP {}", status.as_u16());
    }

    let raw_bytes =
        read_response_bytes_capped(resp, MAX_RELEASES_JSON_BYTES, "Ответ GitHub Releases").await?;

    let releases: Vec<GhRelease> =
        serde_json::from_slice(&raw_bytes).context("Некорректный JSON от GitHub Releases")?;

    let mut best: Option<(SemVer, GhRelease)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some(sv) = SemVer::parse(&rel.tag_name) else {
            continue;
        };
        if !sv.allowed_for_channel(channel, rel.prerelease) {
            continue;
        }
        let is_better = best.as_ref().map(|(prev, _)| sv > *prev).unwrap_or(true);
        if is_better {
            best = Some((sv, rel));
        }
    }

    let Some((latest_sv, latest_rel)) = best else {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_sv.to_string(),
            latest_version: None,
        });
    };

    if latest_sv <= current_sv {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_sv.to_string(),
            latest_version: Some(latest_sv.to_string()),
        });
    }

    let Some((asset, kind)) = select_release_asset(&latest_rel.assets, mode) else {
        bail!(
            "В релизе v{latest_sv} отсутствует пакет для режима {}",
            mode.as_str()
        );
    };
    let safe_asset_name = validate_safe_filename_segment(&asset.name, "имени ассета релиза")?;
    if !is_allowed_download_url(&asset.browser_download_url) {
        bail!(
            "Небезопасный URL артефакта в релизе v{latest_sv}: {}",
            asset.browser_download_url
        );
    }

    let sums_asset = find_sha256sums_asset(&latest_rel.assets)
        .ok_or_else(|| anyhow!("В релизе v{latest_sv} отсутствует файл SHA256SUMS.txt"))?;
    if !is_allowed_download_url(&sums_asset.browser_download_url) {
        bail!("Небезопасный URL файла SHA256SUMS.txt");
    }

    let sums_resp = client
        .get(&sums_asset.browser_download_url)
        .send()
        .await
        .context("Не удалось скачать SHA256SUMS.txt")?
        .error_for_status()
        .context("Ошибка HTTP при загрузке SHA256SUMS.txt")?;
    let sums_bytes =
        read_response_bytes_capped(sums_resp, MAX_SHA256SUMS_BYTES, "SHA256SUMS.txt").await?;
    if sums_bytes.is_empty() {
        bail!("Пустой файл SHA256SUMS.txt");
    }

    let sums_map = parse_sha256sums(&String::from_utf8_lossy(&sums_bytes));
    let asset_key = safe_asset_name.to_ascii_lowercase();
    let sha256 = sums_map.get(&asset_key).cloned().ok_or_else(|| {
        anyhow!("В SHA256SUMS.txt не найдена контрольная сумма для {safe_asset_name}")
    })?;

    let title = latest_rel
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("OPVS v{latest_sv}"));

    Ok(UpdateCheckOutcome::Available(ReleaseUpdate {
        version: latest_sv.to_string(),
        tag_name: latest_rel.tag_name,
        name: title,
        notes: latest_rel.body.unwrap_or_default().trim().to_string(),
        html_url: latest_rel.html_url,
        published_at: latest_rel.published_at.unwrap_or_default(),
        prerelease: latest_rel.prerelease || latest_sv.is_prerelease(),
        asset: ReleaseAssetInfo {
            name: safe_asset_name,
            download_url: asset.browser_download_url.clone(),
            size: asset.size,
            sha256,
            kind,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn spawn_mock_github(
        releases_json_template: String,
        sums_body: String,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let releases_json = releases_json_template.replace("{{BASE}}", &base);

        let handle = thread::spawn(move || {
            // Принимаем до 4 запросов (тесты могут дёрнуть releases + SHA256SUMS)
            for _ in 0..4 {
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
                let (status, content_type, body) = if path == "/releases" {
                    ("200 OK", "application/json", releases_json.as_str())
                } else if path == "/SHA256SUMS.txt" {
                    ("200 OK", "text/plain", sums_body.as_str())
                } else {
                    ("404 Not Found", "text/plain", "not found")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        (format!("{base}/releases"), handle)
    }

    #[test]
    fn normalize_repo_and_parse_sha256sums_work() {
        assert_eq!(normalize_github_repo("").unwrap(), DEFAULT_GITHUB_REPO);
        assert_eq!(
            normalize_github_repo("  my-org/opvs.app  ").unwrap(),
            "my-org/opvs.app"
        );
        assert!(normalize_github_repo("onlyowner").is_err());
        assert!(normalize_github_repo("a/b/c").is_err());
        assert!(normalize_github_repo("../evil").is_err());
        assert!(normalize_github_repo("owner/repo?x=1").is_err());

        let zip_hash = "A".repeat(64);
        let exe_hash = "b".repeat(64);
        let raw = format!(
            "\u{feff}# OPVS release checksums\n\
             {zip_hash}  OPVS-v1.0.0-portable-win64.zip\n\
             {exe_hash} *dist\\OPVS_Setup_v1.0.0.exe\n\
             badhash  ignored.bin\n"
        );
        let parsed = parse_sha256sums(&raw);
        assert_eq!(
            parsed
                .get("opvs-v1.0.0-portable-win64.zip")
                .map(String::as_str),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(
            parsed.get("opvs_setup_v1.0.0.exe").map(String::as_str),
            Some(exe_hash.as_str())
        );
        assert_eq!(parsed.len(), 2);
    }

    #[tokio::test]
    async fn github_check_selects_channel_and_storage_mode_asset_with_sha256() {
        let zip_sha = "1".repeat(64);
        let exe_sha = "2".repeat(64);
        let releases = r#"[
            {
                "tag_name": "v1.1.0-rc.1",
                "name": "OPVS 1.1.0 RC1",
                "body": "Pre-release notes",
                "html_url": "https://github.com/opvs-app/opvs/releases/tag/v1.1.0-rc.1",
                "published_at": "2026-12-24T08:00:00Z",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "OPVS-v1.1.0-rc.1-portable-win64.zip",
                        "browser_download_url": "{{BASE}}/OPVS-v1.1.0-rc.1-portable-win64.zip",
                        "size": 70000000
                    },
                    {
                        "name": "SHA256SUMS.txt",
                        "browser_download_url": "{{BASE}}/SHA256SUMS.txt",
                        "size": 256
                    }
                ]
            },
            {
                "tag_name": "v1.0.0",
                "name": "OPVS 1.0.0",
                "body": "Stable release",
                "html_url": "https://github.com/opvs-app/opvs/releases/tag/v1.0.0",
                "published_at": "2026-12-23T12:00:00Z",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "OPVS-v1.0.0-portable-win64.zip",
                        "browser_download_url": "{{BASE}}/OPVS-v1.0.0-portable-win64.zip",
                        "size": 72000000
                    },
                    {
                        "name": "OPVS_Setup_v1.0.0.exe",
                        "browser_download_url": "{{BASE}}/OPVS_Setup_v1.0.0.exe",
                        "size": 65000000
                    },
                    {
                        "name": "SHA256SUMS.txt",
                        "browser_download_url": "{{BASE}}/SHA256SUMS.txt",
                        "size": 256
                    }
                ]
            }
        ]"#
        .to_string();

        let sums = format!(
            "{zip_sha}  OPVS-v1.0.0-portable-win64.zip\n\
             {exe_sha}  OPVS_Setup_v1.0.0.exe\n\
             {zip_sha}  OPVS-v1.1.0-rc.1-portable-win64.zip\n"
        );

        let (api_url, _srv) = spawn_mock_github(releases, sums);
        let client = build_http_client(Duration::from_secs(5)).unwrap();

        // 1. Stable + Installed -> выбирает v1.0.0 Setup EXE (игнорирует 1.1.0-rc.1)
        let res_inst = check_github_releases_from_url(
            &client,
            &api_url,
            "0.9.0-dev",
            UpdateChannel::Stable,
            StorageMode::Installed,
        )
        .await
        .unwrap();
        match res_inst {
            UpdateCheckOutcome::Available(up) => {
                assert_eq!(up.version, "1.0.0");
                assert!(!up.prerelease);
                assert_eq!(up.asset.name, "OPVS_Setup_v1.0.0.exe");
                assert_eq!(up.asset.kind, UpdateArtifactKind::InstallerExe);
                assert_eq!(up.asset.sha256, exe_sha);
            }
            other => panic!("expected Available, got {other:?}"),
        }

        // 2. Prerelease + Portable -> выбирает v1.1.0-rc.1 Portable ZIP
        let res_pre = check_github_releases_from_url(
            &client,
            &api_url,
            "1.0.0",
            UpdateChannel::Prerelease,
            StorageMode::Portable,
        )
        .await
        .unwrap();
        match res_pre {
            UpdateCheckOutcome::Available(up) => {
                assert_eq!(up.version, "1.1.0-rc.1");
                assert!(up.prerelease);
                assert_eq!(up.asset.kind, UpdateArtifactKind::PortableZip);
                assert_eq!(up.asset.sha256, zip_sha);
            }
            other => panic!("expected Available, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn github_check_rejects_release_without_sha256sums_and_reports_up_to_date() {
        let releases = r#"[
            {
                "tag_name": "v1.0.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "OPVS-v1.0.0-portable-win64.zip",
                        "browser_download_url": "{{BASE}}/OPVS-v1.0.0-portable-win64.zip",
                        "size": 100
                    }
                ]
            }
        ]"#
        .to_string();

        let (api_url, _srv) = spawn_mock_github(releases, String::new());
        let client = build_http_client(Duration::from_secs(5)).unwrap();

        // Уже актуальная версия -> UpToDate (даже без SHA256SUMS.txt)
        let up_to_date = check_github_releases_from_url(
            &client,
            &api_url,
            "1.0.0",
            UpdateChannel::Stable,
            StorageMode::Portable,
        )
        .await
        .unwrap();
        assert_eq!(
            up_to_date,
            UpdateCheckOutcome::UpToDate {
                current_version: "1.0.0".into(),
                latest_version: Some("1.0.0".into()),
            }
        );

        // Более новая версия без SHA256SUMS.txt -> ошибка безопасности
        let missing_sums = check_github_releases_from_url(
            &client,
            &api_url,
            "0.9.0-dev",
            UpdateChannel::Stable,
            StorageMode::Portable,
        )
        .await;
        assert!(missing_sums.is_err());
    }
}
