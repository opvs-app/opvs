use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

pub const UPDATER_USER_AGENT: &str = "OPVS-Updater/1.0 (+https://github.com)";
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub max_bytes: u64,
    pub expected_sha256: Option<String>,
    pub timeout: Duration,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            expected_sha256: None,
            timeout: Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadResult {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractReport {
    pub files_extracted: usize,
    pub bytes_extracted: u64,
}

fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Нормализует строку SHA-256 (64 hex-символа в нижнем регистре).
pub fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    bytes_to_hex_lower(&hasher.finalize())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path)
        .with_context(|| format!("Не удалось открыть файл для SHA-256: {}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("Ошибка чтения файла для SHA-256: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(bytes_to_hex_lower(&hasher.finalize()))
}

/// Проверяет, что строка безопасна как имя файла или сегмент пути (запрет `/`, `\`, `..`, `:` и абсолютных путей).
pub fn validate_safe_filename_segment(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        bail!("Некорректная длина {label}: '{raw}'");
    }
    if trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        bail!("Недопустимые символы в {label}: '{raw}'");
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed.to_string()),
        _ => bail!("Небезопасный путь в {label}: '{raw}'"),
    }
}

/// Потоково читает тело HTTP-ответа с жёстким лимитом байт (защита от OOM на битом/враждебном сервере).
pub async fn read_response_bytes_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            bail!("{label} превышает допустимый лимит размера ({max_bytes} Б)");
        }
    }
    let init_cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or(0)
        .min(64 * 1024);
    let mut buf = Vec::with_capacity(init_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("Ошибка чтения потока: {label}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("{label} превышает допустимый лимит размера ({max_bytes} Б)");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Разрешает строго HTTPS (а для локальных стендов/тестов — loopback `http://127.0.0.1` / `localhost`).
pub fn is_allowed_download_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 2048 || s.chars().any(char::is_whitespace) {
        return false;
    }
    let low = s.to_ascii_lowercase();
    if let Some(rest) = low.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        return !host.is_empty() && !host.starts_with('.');
    }
    if let Some(rest) = low.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        return authority == "127.0.0.1"
            || authority.starts_with("127.0.0.1:")
            || authority == "localhost"
            || authority.starts_with("localhost:")
            || authority == "[::1]"
            || authority.starts_with("[::1]:");
    }
    false
}

pub fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .user_agent(UPDATER_USER_AGENT)
        .build()
        .context("Не удалось создать HTTP-клиент обновлений")
}

/// HTTP-клиент для скачивания крупных бинарников и архивов:
/// ограничивает только простой сокета (`read_timeout`), не обрывая долгую стабильную загрузку.
pub fn build_download_client(read_timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(read_timeout)
        .user_agent(UPDATER_USER_AGENT)
        .build()
        .context("Не удалось создать HTTP-клиент загрузки")
}

/// Потоково скачивает файл во временный `.part`, на лету считает SHA-256 и контролирует лимит размера.
/// Атомарно переносит файл в `dest_path` только после полной проверки целостности.
pub async fn download_to_file<F>(
    client: &reqwest::Client,
    url: &str,
    dest_path: &Path,
    opts: &DownloadOptions,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<DownloadResult>
where
    F: FnMut(DownloadProgress),
{
    if !is_allowed_download_url(url) {
        bail!("Недопустимый URL загрузки (требуется HTTPS): {url}");
    }
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        bail!("Загрузка отменена");
    }

    let expected_sha = match opts.expected_sha256.as_deref() {
        Some(raw) => {
            let clean = normalize_sha256_hex(raw)
                .ok_or_else(|| anyhow!("Некорректный формат SHA-256: {raw}"))?;
            Some(clean)
        }
        None => None,
    };

    if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать папку загрузки: {}", parent.display()))?;
    }

    let part_name = format!(
        "{}.part",
        dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
    );
    let part_path = dest_path.with_file_name(part_name);
    let _ = fs::remove_file(&part_path);

    let transfer_fut = async {
        let mut resp = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("Ошибка сети при загрузке {url}"))?
            .error_for_status()
            .with_context(|| format!("Сервер вернул ошибку при загрузке {url}"))?;

        let final_url = resp.url().as_str();
        if !is_allowed_download_url(final_url) {
            bail!("Небезопасный редирект при загрузке (требуется HTTPS): {final_url}");
        }

        let total = resp.content_length();
        if let Some(len) = total {
            if len > opts.max_bytes {
                bail!(
                    "Размер файла ({len} Б) превышает допустимый лимит ({} Б)",
                    opts.max_bytes
                );
            }
        }

        let file = File::create(&part_path).with_context(|| {
            format!("Не удалось создать временный файл {}", part_path.display())
        })?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;

        on_progress(DownloadProgress { downloaded, total });

        while let Some(chunk) = resp
            .chunk()
            .await
            .with_context(|| format!("Ошибка чтения потока при загрузке {url}"))?
        {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                bail!("Загрузка отменена");
            }
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > opts.max_bytes {
                bail!(
                    "Загрузка прервана: превышен лимит размера ({} Б)",
                    opts.max_bytes
                );
            }
            hasher.update(&chunk);
            writer
                .write_all(&chunk)
                .with_context(|| format!("Ошибка записи на диск: {}", part_path.display()))?;
            on_progress(DownloadProgress { downloaded, total });
        }

        writer
            .flush()
            .with_context(|| format!("Ошибка сброса буфера файла {}", part_path.display()))?;
        let sha256 = bytes_to_hex_lower(&hasher.finalize());
        Ok((downloaded, sha256))
    };

    let write_res: Result<(u64, String)> = if opts.timeout.is_zero() {
        transfer_fut.await
    } else {
        match tokio::time::timeout(opts.timeout, transfer_fut).await {
            Ok(inner) => inner,
            Err(_) => Err(anyhow!(
                "Превышен общий таймаут загрузки ({} с)",
                opts.timeout.as_secs()
            )),
        }
    };

    let (bytes, sha256) = match write_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }
    };

    if let Some(expected) = expected_sha {
        if sha256 != expected {
            let _ = fs::remove_file(&part_path);
            bail!("Контрольная сумма SHA-256 не совпала (ожидалось {expected}, получено {sha256})");
        }
    }

    if let Err(err) = fs::rename(&part_path, dest_path) {
        let _ = fs::remove_file(&part_path);
        return Err(err).with_context(|| {
            format!(
                "Не удалось переместить загруженный файл в {}",
                dest_path.display()
            )
        });
    }

    Ok(DownloadResult {
        path: dest_path.to_path_buf(),
        bytes,
        sha256,
    })
}

/// Безопасно распаковывает ZIP с диска с защитой от Zip Slip, симлинков и ZIP-бомб.
pub fn extract_zip_file_safe(
    zip_path: &Path,
    dest_dir: &Path,
    max_unpacked_bytes: u64,
) -> Result<ExtractReport> {
    let file = File::open(zip_path)
        .with_context(|| format!("Не удалось открыть ZIP-архив {}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file))
        .with_context(|| format!("Повреждённый ZIP-архив {}", zip_path.display()))?;

    if archive.len() > MAX_ZIP_ENTRIES {
        bail!(
            "ZIP-архив содержит слишком много элементов ({} > {MAX_ZIP_ENTRIES})",
            archive.len()
        );
    }

    fs::create_dir_all(dest_dir)
        .with_context(|| format!("Не удалось создать папку распаковки {}", dest_dir.display()))?;

    let mut files_extracted: usize = 0;
    let mut bytes_extracted: u64 = 0;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .with_context(|| format!("Ошибка чтения элемента #{i} в ZIP-архиве"))?;

        // Отклоняем симлинки (Unix S_IFLNK = 0o120000)
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170_000) == 0o120_000)
        {
            bail!("ZIP-архив содержит запрещённую символическую ссылку");
        }

        let Some(rel_path) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            bail!("Небезопасный путь внутри ZIP-архива");
        };
        if rel_path.as_os_str().is_empty()
            || rel_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            bail!("Обнаружен выход за пределы папки при распаковке ZIP");
        }

        let out_path = dest_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .with_context(|| format!("Не удалось создать директорию {}", out_path.display()))?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Не удалось создать папку {}", parent.display()))?;
        }

        let remaining = max_unpacked_bytes.saturating_sub(bytes_extracted);
        let mut limited = entry.take(remaining.saturating_add(1));
        let mut out_file = BufWriter::new(
            File::create(&out_path)
                .with_context(|| format!("Не удалось создать файл {}", out_path.display()))?,
        );
        let copied = io::copy(&mut limited, &mut out_file)
            .with_context(|| format!("Ошибка распаковки файла {}", out_path.display()))?;
        out_file.flush()?;

        if copied > remaining {
            bail!("Распакованный ZIP-архив превышает допустимый лимит ({max_unpacked_bytes} Б)");
        }

        bytes_extracted = bytes_extracted.saturating_add(copied);
        files_extracted = files_extracted.saturating_add(1);
    }

    Ok(ExtractReport {
        files_extracted,
        bytes_extracted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use zip::write::SimpleFileOptions;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("opvs_updater_dl_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spawn_single_http_server(body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/payload.bin"), handle)
    }

    #[test]
    fn sha256_and_url_validators_work() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_bytes(b"abc"), expected);
        assert_eq!(
            normalize_sha256_hex(&expected.to_ascii_uppercase()).as_deref(),
            Some(expected)
        );
        assert!(normalize_sha256_hex("short").is_none());
        assert!(normalize_sha256_hex(&"z".repeat(64)).is_none());

        assert!(is_allowed_download_url(
            "https://github.com/owner/opvs/releases/download/v1.0.0/opvs.zip"
        ));
        assert!(is_allowed_download_url("http://127.0.0.1:8080/test.zip"));
        assert!(!is_allowed_download_url("http://example.com/test.zip"));
        assert!(!is_allowed_download_url("file:///C:/Windows/win.ini"));
        assert!(!is_allowed_download_url("https://example.com/a b.zip"));

        assert_eq!(
            validate_safe_filename_segment("OPVS-v1.0.0-portable-win64.zip", "asset").unwrap(),
            "OPVS-v1.0.0-portable-win64.zip"
        );
        assert!(validate_safe_filename_segment("../evil.exe", "asset").is_err());
        assert!(validate_safe_filename_segment("dir/file.zip", "asset").is_err());
        assert!(validate_safe_filename_segment("dir\\file.zip", "asset").is_err());
        assert!(validate_safe_filename_segment("C:evil.exe", "asset").is_err());

        let dir = temp_dir("sha_file");
        let f = dir.join("abc.txt");
        fs::write(&f, b"abc").unwrap();
        assert_eq!(sha256_file(&f).unwrap(), expected);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_zip_safe_handles_clean_traversal_symlink_and_size_limit() {
        let dir = temp_dir("zip");

        // 1. Чистый архив
        let ok_zip = dir.join("ok.zip");
        {
            let mut zw = zip::ZipWriter::new(File::create(&ok_zip).unwrap());
            zw.start_file("assets/test.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"hello opvs").unwrap();
            zw.finish().unwrap();
        }
        let out_ok = dir.join("out_ok");
        let rep = extract_zip_file_safe(&ok_zip, &out_ok, 1024).unwrap();
        assert_eq!(rep.files_extracted, 1);
        assert_eq!(rep.bytes_extracted, 10);
        assert_eq!(
            fs::read_to_string(out_ok.join("assets/test.txt")).unwrap(),
            "hello opvs"
        );

        // 2. Превышение лимита распаковки (защита от ZIP-бомбы)
        let out_small = dir.join("out_small");
        assert!(extract_zip_file_safe(&ok_zip, &out_small, 5).is_err());

        // 3. Zip Slip
        let bad_zip = dir.join("bad.zip");
        {
            let mut zw = zip::ZipWriter::new(File::create(&bad_zip).unwrap());
            zw.start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_zip_file_safe(&bad_zip, &dir.join("out_bad"), 1024).is_err());

        // 4. Симлинк внутри ZIP
        let sym_zip = dir.join("sym.zip");
        {
            let mut zw = zip::ZipWriter::new(File::create(&sym_zip).unwrap());
            zw.add_symlink("link", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_zip_file_safe(&sym_zip, &dir.join("out_sym"), 1024).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_to_file_verifies_sha256_size_limit_and_cancellation() {
        let dir = temp_dir("http");
        let client = build_http_client(Duration::from_secs(10)).unwrap();

        // 1. Успешная загрузка + проверка SHA-256 + прогресс
        let payload = b"opvs-release-binary-payload-1234567890".to_vec();
        let expected_sha = sha256_bytes(&payload);
        let (url, srv) = spawn_single_http_server(payload.clone());
        let dest = dir.join("ok.bin");
        let mut seen_progress = Vec::new();
        let res = download_to_file(
            &client,
            &url,
            &dest,
            &DownloadOptions {
                max_bytes: 1024,
                expected_sha256: Some(expected_sha.clone()),
                timeout: Duration::from_secs(10),
            },
            None,
            |p| seen_progress.push(p),
        )
        .await
        .unwrap();
        let _ = srv.join();
        assert_eq!(res.bytes, payload.len() as u64);
        assert_eq!(res.sha256, expected_sha);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert!(seen_progress
            .last()
            .is_some_and(|p| p.downloaded == res.bytes));

        // 2. Несовпадение SHA-256 удаляет `.part` и не создаёт целевой файл
        let (url2, srv2) = spawn_single_http_server(b"tampered".to_vec());
        let bad_dest = dir.join("bad_sha.bin");
        let err = download_to_file(
            &client,
            &url2,
            &bad_dest,
            &DownloadOptions {
                max_bytes: 1024,
                expected_sha256: Some("0".repeat(64)),
                timeout: Duration::from_secs(10),
            },
            None,
            |_| {},
        )
        .await;
        let _ = srv2.join();
        assert!(err.is_err());
        assert!(!bad_dest.exists());
        assert!(!dir.join("bad_sha.bin.part").exists());

        // 3. Превышение лимита размера
        let (url3, srv3) = spawn_single_http_server(vec![0u8; 256]);
        let big_dest = dir.join("too_big.bin");
        let err_big = download_to_file(
            &client,
            &url3,
            &big_dest,
            &DownloadOptions {
                max_bytes: 64,
                expected_sha256: None,
                timeout: Duration::from_secs(10),
            },
            None,
            |_| {},
        )
        .await;
        let _ = srv3.join();
        assert!(err_big.is_err());
        assert!(!big_dest.exists());

        // 4. Отмена до старта
        let cancel = AtomicBool::new(true);
        let err_cancel = download_to_file(
            &client,
            "https://example.com/opvs.zip",
            &dir.join("cancelled.bin"),
            &DownloadOptions::default(),
            Some(&cancel),
            |_| {},
        )
        .await;
        assert!(err_cancel.is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
