use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use opvs_core::paths::{AppPaths, StorageMode};
use tracing::{info, warn};

use crate::download::{extract_zip_file_safe, sha256_file, DEFAULT_MAX_UNPACKED_BYTES};
use crate::github::{ReleaseUpdate, UpdateArtifactKind};

pub const CLI_APPLY_UPDATE: &str = "--apply-update";
pub const CLI_POST_UPDATE_CLEANUP: &str = "--post-update-cleanup";
pub const UPDATER_HELPER_EXE: &str = "opvs-updater.exe";
pub const LAST_UPDATE_ERROR_FILE: &str = "last_error.txt";

const PARENT_WAIT_TIMEOUT_MS: u32 = 30_000;
const FILE_OP_MAX_ATTEMPTS: usize = 20;
const FILE_OP_RETRY_DELAY_MS: u64 = 150;

/// Специальные CLI-команды автообновления, перехватываемые в `main.rs` до Single Instance и Slint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdaterCliAction {
    ApplyPortable {
        staging_dir: PathBuf,
        target_dir: PathBuf,
        parent_pid: u32,
        force_portable: bool,
    },
    PostUpdateCleanup,
}

/// Разбирает аргументы командной строки на наличие сервисных флагов автообновления.
pub fn parse_updater_cli_args(args: &[String]) -> Option<UpdaterCliAction> {
    let mut i = 0;
    while i < args.len() {
        let cur = args[i].trim();
        if cur.eq_ignore_ascii_case(CLI_APPLY_UPDATE) {
            let staging = PathBuf::from(args.get(i + 1)?.trim().trim_matches('"'));
            let target = PathBuf::from(args.get(i + 2)?.trim().trim_matches('"'));
            let parent_pid = args.get(i + 3)?.trim().parse::<u32>().ok()?;
            let force_portable = args
                .iter()
                .any(|a| a.trim().eq_ignore_ascii_case("--portable"));
            return Some(UpdaterCliAction::ApplyPortable {
                staging_dir: staging,
                target_dir: target,
                parent_pid,
                force_portable,
            });
        }
        if cur.eq_ignore_ascii_case(CLI_POST_UPDATE_CLEANUP) {
            return Some(UpdaterCliAction::PostUpdateCleanup);
        }
        i += 1;
    }
    None
}

/// Подготовленное и проверенное обновление, готовое к запуску после закрытия OPVS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedUpdate {
    Portable {
        version: String,
        helper_exe: PathBuf,
        staging_root: PathBuf,
        target_dir: PathBuf,
        force_portable: bool,
    },
    Installer {
        version: String,
        installer_exe: PathBuf,
    },
}

/// Готовит скачанный и проверенный по SHA-256 релиз к установке.
/// В режиме `Dev` физическая подмена бинарников заблокирована.
pub fn prepare_downloaded_update(
    paths: &AppPaths,
    release: &ReleaseUpdate,
    downloaded_file: &Path,
    force_portable_arg: bool,
) -> Result<PreparedUpdate> {
    if paths.mode == StorageMode::Dev {
        bail!("В режиме разработки (dev) автоустановка обновлений заблокирована");
    }

    let actual_sha = sha256_file(downloaded_file)?;
    if !actual_sha.eq_ignore_ascii_case(&release.asset.sha256) {
        bail!(
            "Повторная проверка SHA-256 не пройдена для {} (ожидалось {}, получено {actual_sha})",
            downloaded_file.display(),
            release.asset.sha256
        );
    }

    match (paths.mode, release.asset.kind) {
        (StorageMode::Portable, UpdateArtifactKind::PortableZip) => {
            let staging_dir = paths.updates_staging_dir();
            if staging_dir.exists() {
                fs::remove_dir_all(&staging_dir).with_context(|| {
                    format!(
                        "Не удалось очистить папку staging {}",
                        staging_dir.display()
                    )
                })?;
            }
            extract_zip_file_safe(downloaded_file, &staging_dir, DEFAULT_MAX_UNPACKED_BYTES)?;

            let staging_root = resolve_portable_staging_root(&staging_dir)?;
            let current_exe =
                std::env::current_exe().context("Не удалось определить путь текущего opvs.exe")?;
            let helper_exe = paths.updates_dir().join(UPDATER_HELPER_EXE);
            if let Some(parent) = helper_exe.parent() {
                fs::create_dir_all(parent)?;
            }
            let _ = fs::remove_file(&helper_exe);
            fs::copy(&current_exe, &helper_exe).with_context(|| {
                format!(
                    "Не удалось скопировать хелпер обновления в {}",
                    helper_exe.display()
                )
            })?;

            Ok(PreparedUpdate::Portable {
                version: release.version.clone(),
                helper_exe,
                staging_root,
                target_dir: paths.resource_dir.clone(),
                force_portable: force_portable_arg,
            })
        }
        (StorageMode::Installed, UpdateArtifactKind::InstallerExe) => {
            Ok(PreparedUpdate::Installer {
                version: release.version.clone(),
                installer_exe: downloaded_file.to_path_buf(),
            })
        }
        (mode, kind) => bail!(
            "Несовместимый тип пакета ({kind:?}) для режима хранения {}",
            mode.as_str()
        ),
    }
}

/// Запускает подготовленный установщик или хелпер замены бинарника.
/// Вызывать непосредственно перед чистым выходом основного процесса OPVS.
pub fn spawn_prepared_update(prepared: &PreparedUpdate) -> Result<()> {
    match prepared {
        PreparedUpdate::Portable {
            helper_exe,
            staging_root,
            target_dir,
            force_portable,
            ..
        } => {
            let pid = std::process::id();
            let mut cmd = Command::new(helper_exe);
            cmd.arg(CLI_APPLY_UPDATE)
                .arg(staging_root)
                .arg(target_dir)
                .arg(pid.to_string());
            if *force_portable {
                cmd.arg("--portable");
            }
            cmd.spawn().with_context(|| {
                format!(
                    "Не удалось запустить хелпер обновления {}",
                    helper_exe.display()
                )
            })?;
            info!(
                helper = %helper_exe.display(),
                staging = %staging_root.display(),
                target = %target_dir.display(),
                pid,
                "Spawned portable update helper"
            );
            Ok(())
        }
        PreparedUpdate::Installer { installer_exe, .. } => {
            Command::new(installer_exe)
                .args(["/SILENT", "/CLOSEAPPLICATIONS", "/LAUNCHOPVS"])
                .spawn()
                .with_context(|| {
                    format!(
                        "Не удалось запустить установщик {}",
                        installer_exe.display()
                    )
                })?;
            info!(
                installer = %installer_exe.display(),
                "Spawned Inno Setup silent updater"
            );
            Ok(())
        }
    }
}

/// Находит корень распакованного Portable-архива (поддерживает и плоский ZIP, и ZIP с одной корневой папкой).
pub fn resolve_portable_staging_root(staging_dir: &Path) -> Result<PathBuf> {
    if staging_dir.join("opvs.exe").is_file() {
        return Ok(staging_dir.to_path_buf());
    }
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(staging_dir)
        .with_context(|| format!("Не удалось прочитать {}", staging_dir.display()))?
    {
        let path = entry?.path();
        if path.is_dir() {
            subdirs.push(path);
        }
    }
    if subdirs.len() == 1 && subdirs[0].join("opvs.exe").is_file() {
        return Ok(subdirs.remove(0));
    }
    bail!(
        "В распакованном обновлении не найден opvs.exe ({})",
        staging_dir.display()
    );
}

/// Проверяет, нужно ли оберегать уже существующий пользовательский файл при накатывании Portable-обновления.
pub fn should_preserve_existing_target(rel_path: &Path) -> bool {
    let parts: Vec<String> = rel_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return true;
    }

    // Пользовательские конфиги, кэши и маркеры портативности в корне
    if parts.len() == 1 {
        let name = parts[0].as_str();
        if matches!(name, "portable.flag" | "portable.txt" | ".portable") {
            return true;
        }
        if name.starts_with("opvs_") && name.ends_with(".json") {
            return true;
        }
    }

    // Рабочие директории данных пользователя (кэши, профили WebView2, базы AdBlock, обновления)
    if parts[0] == "data" && parts.len() >= 2 {
        let sub = parts[1].as_str();
        if matches!(sub, "adblock" | "extensions" | "thumb_cache" | "updates")
            || sub.starts_with("webview_profile")
            || sub == "adblock_whitelist.txt"
        {
            return true;
        }
    }

    // Хранилище и скачанные бинарники плагинов (например, plugins/yt-dlp/storage.json и bin/ffmpeg.exe)
    if parts[0] == "plugins" && parts.len() >= 3 {
        let sub = parts[2].as_str();
        if sub == "storage.json" || sub == "bin" {
            return true;
        }
    }

    false
}

fn collect_relative_files(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in
        fs::read_dir(cur).with_context(|| format!("Не удалось прочитать {}", cur.display()))?
    {
        let path = entry?.path();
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

fn copy_with_retry(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать папку {}", parent.display()))?;
    }
    let mut last_err = None;
    for attempt in 0..FILE_OP_MAX_ATTEMPTS {
        match fs::copy(src, dst) {
            Ok(_) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < FILE_OP_MAX_ATTEMPTS {
                    thread::sleep(Duration::from_millis(FILE_OP_RETRY_DELAY_MS));
                }
            }
        }
    }
    Err(anyhow!(
        "Не удалось скопировать {} -> {}: {}",
        src.display(),
        dst.display(),
        last_err.unwrap()
    ))
}

fn replace_file_with_retry(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать папку {}", parent.display()))?;
    }

    let tmp_name = format!(
        "{}.opvs_new",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    );
    let tmp_dst = dst.with_file_name(tmp_name);
    let _ = fs::remove_file(&tmp_dst);

    fs::copy(src, &tmp_dst).with_context(|| {
        format!(
            "Не удалось подготовить файл {} -> {}",
            src.display(),
            tmp_dst.display()
        )
    })?;

    let mut last_err = None;
    for attempt in 0..FILE_OP_MAX_ATTEMPTS {
        if dst.is_dir() {
            let _ = fs::remove_file(&tmp_dst);
            bail!(
                "Целевой путь является директорией, замена невозможна: {}",
                dst.display()
            );
        }
        match fs::rename(&tmp_dst, dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < FILE_OP_MAX_ATTEMPTS {
                    thread::sleep(Duration::from_millis(FILE_OP_RETRY_DELAY_MS));
                }
            }
        }
    }

    let _ = fs::remove_file(&tmp_dst);
    Err(anyhow!(
        "Не удалось заменить файл {}: {}",
        dst.display(),
        last_err.unwrap()
    ))
}

/// Атомарно применяет файлы из `staging_dir` в `target_dir` с сохранением бэкапа в `rollback_dir`
/// и автоматическим откатом всех изменений при любой ошибке.
pub fn apply_staged_files_with_rollback(
    staging_dir: &Path,
    target_dir: &Path,
    rollback_dir: &Path,
) -> Result<usize> {
    if !staging_dir.is_dir() {
        bail!("Папка staging не найдена: {}", staging_dir.display());
    }
    if !target_dir.is_dir() {
        bail!("Целевая папка OPVS не найдена: {}", target_dir.display());
    }
    if let (Ok(c_stage), Ok(c_target)) =
        (fs::canonicalize(staging_dir), fs::canonicalize(target_dir))
    {
        if c_stage == c_target {
            bail!(
                "Папка staging совпадает с целевой папкой OPVS: {}",
                target_dir.display()
            );
        }
    }

    let mut files = Vec::new();
    collect_relative_files(staging_dir, staging_dir, &mut files)?;
    files.sort();
    if files.is_empty() {
        bail!("Папка staging пуста: {}", staging_dir.display());
    }

    if rollback_dir.exists() {
        let _ = fs::remove_dir_all(rollback_dir);
    }
    fs::create_dir_all(rollback_dir)
        .with_context(|| format!("Не удалось создать папку отката {}", rollback_dir.display()))?;

    let mut backed_up: Vec<PathBuf> = Vec::new();
    let mut newly_created: Vec<PathBuf> = Vec::new();
    let mut applied_count: usize = 0;

    let apply_res: Result<()> = (|| {
        for rel in &files {
            let src = staging_dir.join(rel);
            let dst = target_dir.join(rel);

            if dst.exists() && should_preserve_existing_target(rel) {
                continue;
            }

            if dst.is_file() {
                let backup = rollback_dir.join(rel);
                copy_with_retry(&dst, &backup)?;
                backed_up.push(rel.clone());
            } else if !dst.exists() {
                newly_created.push(rel.clone());
            }

            replace_file_with_retry(&src, &dst)?;
            applied_count += 1;
        }
        Ok(())
    })();

    if let Err(apply_err) = apply_res {
        warn!(
            error = %apply_err,
            backed_up = backed_up.len(),
            newly_created = newly_created.len(),
            "Portable update failed; rolling back to previous files"
        );
        for rel in newly_created.iter().rev() {
            let _ = fs::remove_file(target_dir.join(rel));
        }
        for rel in backed_up.iter().rev() {
            let backup = rollback_dir.join(rel);
            let dst = target_dir.join(rel);
            if backup.is_file() {
                let _ = replace_file_with_retry(&backup, &dst);
            }
        }
        return Err(apply_err);
    }

    Ok(applied_count)
}

#[cfg(target_os = "windows")]
fn wait_for_parent_exit(parent_pid: u32, timeout_ms: u32) -> Result<()> {
    if parent_pid == 0 {
        return Ok(());
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    let wait_res = unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, parent_pid);
        if handle == 0 {
            WAIT_OBJECT_0
        } else {
            let res = WaitForSingleObject(handle, timeout_ms);
            let _ = CloseHandle(handle);
            res
        }
    };

    if wait_res == WAIT_TIMEOUT {
        bail!("Истекло время ожидания закрытия OPVS (PID {parent_pid}); обновление отменено");
    }
    if wait_res != WAIT_OBJECT_0 {
        warn!(
            wait_res,
            parent_pid, "WaitForSingleObject returned unexpected code"
        );
    }

    // Короткая пауза, чтобы ОС и антивирус отпустили хэндлы на `opvs.exe` / `libmpv-2.dll`
    thread::sleep(Duration::from_millis(250));
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn wait_for_parent_exit(parent_pid: u32, _timeout_ms: u32) -> Result<()> {
    if parent_pid != 0 {
        thread::sleep(Duration::from_millis(400));
    }
    Ok(())
}

fn write_last_update_error(path: &Path, message: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let clean: String = message.trim().chars().take(600).collect();
    if !clean.is_empty() {
        let _ = fs::write(path, clean);
    }
}

/// Читает и удаляет сообщение о последней ошибке применения Portable-обновления (если была).
pub fn take_last_update_error(paths: &AppPaths) -> Option<String> {
    let path = paths.updates_dir().join(LAST_UPDATE_ERROR_FILE);
    let raw = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn relaunch_opvs(target_dir: &Path, post_cleanup: bool, force_portable: bool) -> Result<()> {
    let relaunch_exe = target_dir.join("opvs.exe");
    let mut cmd = Command::new(&relaunch_exe);
    if post_cleanup {
        cmd.arg(CLI_POST_UPDATE_CLEANUP);
    }
    if force_portable {
        cmd.arg("--portable");
    }
    cmd.spawn()
        .with_context(|| format!("Не удалось перезапустить {}", relaunch_exe.display()))?;
    Ok(())
}

/// Полный цикл хелпера `--apply-update`: ждёт выхода старого OPVS, накатывает обновление
/// (с откатом, записью `last_error.txt` и перезапуском старой версии при сбое)
/// и перезапускает `opvs.exe --post-update-cleanup`.
pub fn run_portable_update_helper(
    staging_dir: &Path,
    target_dir: &Path,
    parent_pid: u32,
    force_portable: bool,
) -> Result<()> {
    let err_file = target_dir
        .join("data")
        .join("updates")
        .join(LAST_UPDATE_ERROR_FILE);
    let _ = fs::remove_file(&err_file);

    if let Err(wait_err) = wait_for_parent_exit(parent_pid, PARENT_WAIT_TIMEOUT_MS) {
        // Родительский OPVS ещё жив — не затираем файлы и не плодим второй процесс
        write_last_update_error(&err_file, &format!("{wait_err:#}"));
        return Err(wait_err);
    }

    let rollback_dir = target_dir.join("data").join("updates").join("rollback");
    match apply_staged_files_with_rollback(staging_dir, target_dir, &rollback_dir) {
        Ok(applied) => {
            info!(
                applied,
                target = %target_dir.display(),
                "Portable update applied successfully"
            );
            relaunch_opvs(target_dir, true, force_portable)
                .context("Обновление применено, но не удалось перезапустить OPVS")?;
            Ok(())
        }
        Err(apply_err) => {
            write_last_update_error(&err_file, &format!("{apply_err:#}"));
            // Перезапускаем откатившийся OPVS с пост-очисткой (`last_error.txt` сохранится для показа в UI)
            if let Err(relaunch_err) = relaunch_opvs(target_dir, true, force_portable) {
                warn!(
                    error = %relaunch_err,
                    "Failed to relaunch rolled-back OPVS after update failure"
                );
            }
            Err(apply_err)
        }
    }
}

/// Очищает временные артефакты после обновления (`opvs-updater.exe`, `staging`, `rollback`, скачанные пакеты).
/// Файл `last_error.txt` намеренно не трогается — его забирает и удаляет `take_last_update_error`.
pub fn cleanup_post_update(paths: &AppPaths) {
    let updates_dir = paths.updates_dir();
    if !updates_dir.is_dir() {
        return;
    }

    // Хелпер может ещё завершать выход — пробуем удалить с мягкой задержкой
    let helper = updates_dir.join(UPDATER_HELPER_EXE);
    if helper.is_file() {
        for attempt in 0..8 {
            if fs::remove_file(&helper).is_ok() {
                break;
            }
            if attempt + 1 < 8 {
                thread::sleep(Duration::from_millis(150));
            }
        }
    }

    let _ = fs::remove_dir_all(paths.updates_staging_dir());
    let _ = fs::remove_dir_all(paths.updates_rollback_dir());
    let _ = fs::remove_dir_all(updates_dir.join("downloads"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("opvs_updater_apply_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cli_parser_handles_apply_and_cleanup_modes() {
        let apply_args = vec![
            "--apply-update".to_string(),
            r"F:\OPVS\data\updates\staging".to_string(),
            r"F:\OPVS".to_string(),
            "4242".to_string(),
            "--portable".to_string(),
        ];
        assert_eq!(
            parse_updater_cli_args(&apply_args),
            Some(UpdaterCliAction::ApplyPortable {
                staging_dir: PathBuf::from(r"F:\OPVS\data\updates\staging"),
                target_dir: PathBuf::from(r"F:\OPVS"),
                parent_pid: 4242,
                force_portable: true,
            })
        );

        let cleanup_args = vec!["--post-update-cleanup".to_string()];
        assert_eq!(
            parse_updater_cli_args(&cleanup_args),
            Some(UpdaterCliAction::PostUpdateCleanup)
        );

        let normal_args = vec!["--minimized".to_string(), "movie.mkv".to_string()];
        assert_eq!(parse_updater_cli_args(&normal_args), None);
    }

    #[test]
    fn preserve_rules_protect_user_configs_data_and_plugin_storage() {
        assert!(should_preserve_existing_target(Path::new(
            "opvs_config.json"
        )));
        assert!(should_preserve_existing_target(Path::new(
            "opvs_library.json"
        )));
        assert!(should_preserve_existing_target(Path::new("portable.flag")));
        assert!(should_preserve_existing_target(Path::new(
            "data/adblock/engine.dat"
        )));
        assert!(should_preserve_existing_target(Path::new(
            "data/webview_profile/Cache"
        )));
        assert!(should_preserve_existing_target(Path::new(
            "plugins/yt-dlp/storage.json"
        )));
        assert!(should_preserve_existing_target(Path::new(
            "plugins/yt-dlp/bin/ffmpeg.exe"
        )));

        assert!(!should_preserve_existing_target(Path::new("opvs.exe")));
        assert!(!should_preserve_existing_target(Path::new(
            "assets/libmpv-2.dll"
        )));
        assert!(!should_preserve_existing_target(Path::new(
            "assets/opvs_icons.dll"
        )));
        assert!(!should_preserve_existing_target(Path::new(
            "plugins/yt-dlp/init.lua"
        )));
        assert!(!should_preserve_existing_target(Path::new(
            "data/themes/custom-example/theme.json"
        )));
    }

    #[test]
    fn apply_staged_files_updates_binaries_and_preserves_user_data() {
        let root = temp_dir("ok");
        let target = root.join("target");
        let staging = root.join("staging");
        let rollback = root.join("rollback");

        fs::create_dir_all(target.join("assets")).unwrap();
        fs::create_dir_all(target.join("plugins/yt-dlp")).unwrap();
        fs::write(target.join("opvs.exe"), b"old-exe").unwrap();
        fs::write(target.join("assets/opvs_icons.dll"), b"old-dll").unwrap();
        fs::write(target.join("opvs_config.json"), b"{\"volume\":77}").unwrap();
        fs::write(target.join("portable.flag"), b"user-flag").unwrap();
        fs::write(target.join("plugins/yt-dlp/init.lua"), b"old-lua").unwrap();
        fs::write(target.join("plugins/yt-dlp/storage.json"), b"{\"k\":1}").unwrap();

        fs::create_dir_all(staging.join("assets")).unwrap();
        fs::create_dir_all(staging.join("plugins/yt-dlp")).unwrap();
        fs::write(staging.join("opvs.exe"), b"new-exe").unwrap();
        fs::write(staging.join("assets/opvs_icons.dll"), b"new-dll").unwrap();
        fs::write(staging.join("assets/new_asset.txt"), b"added").unwrap();
        fs::write(staging.join("opvs_config.json"), b"{\"volume\":10}").unwrap();
        fs::write(staging.join("portable.flag"), b"new-flag").unwrap();
        fs::write(staging.join("plugins/yt-dlp/init.lua"), b"new-lua").unwrap();
        fs::write(staging.join("plugins/yt-dlp/storage.json"), b"{}").unwrap();

        let applied = apply_staged_files_with_rollback(&staging, &target, &rollback).unwrap();
        assert_eq!(applied, 4); // opvs.exe, opvs_icons.dll, new_asset.txt, init.lua

        assert_eq!(fs::read(target.join("opvs.exe")).unwrap(), b"new-exe");
        assert_eq!(
            fs::read(target.join("assets/opvs_icons.dll")).unwrap(),
            b"new-dll"
        );
        assert_eq!(
            fs::read(target.join("assets/new_asset.txt")).unwrap(),
            b"added"
        );
        assert_eq!(
            fs::read(target.join("plugins/yt-dlp/init.lua")).unwrap(),
            b"new-lua"
        );
        // Пользовательские файлы не тронуты
        assert_eq!(
            fs::read(target.join("opvs_config.json")).unwrap(),
            b"{\"volume\":77}"
        );
        assert_eq!(
            fs::read(target.join("portable.flag")).unwrap(),
            b"user-flag"
        );
        assert_eq!(
            fs::read(target.join("plugins/yt-dlp/storage.json")).unwrap(),
            b"{\"k\":1}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_staged_files_rolls_back_all_changes_on_error() {
        let root = temp_dir("rollback");
        let target = root.join("target");
        let staging = root.join("staging");
        let rollback = root.join("rollback");

        fs::create_dir_all(target.join("assets")).unwrap();
        fs::write(target.join("a_first.bin"), b"original-v1").unwrap();
        // Делаем целевой путь z_fail.bin директорией, чтобы гарантированно вызвать сбой на последнем файле
        fs::create_dir_all(target.join("z_fail.bin")).unwrap();

        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("a_first.bin"), b"updated-v2").unwrap();
        fs::write(staging.join("b_brand_new.bin"), b"new-file").unwrap();
        fs::write(staging.join("z_fail.bin"), b"boom").unwrap();

        let err = apply_staged_files_with_rollback(&staging, &target, &rollback);
        assert!(err.is_err());

        // Первый файл должен откатиться к original-v1, а свежесозданный — удалиться
        assert_eq!(
            fs::read(target.join("a_first.bin")).unwrap(),
            b"original-v1"
        );
        assert!(!target.join("b_brand_new.bin").exists());
        assert!(target.join("z_fail.bin").is_dir());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_rejects_same_dir_and_take_last_error_roundtrips() {
        let root = temp_dir("guard_err");
        let app_dir = root.join("app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("opvs.exe"), b"exe").unwrap();

        assert!(apply_staged_files_with_rollback(&app_dir, &app_dir, &root.join("rb")).is_err());

        let paths = AppPaths::resolve_with(&app_dir, None, None, None, true);
        paths.ensure_writable_dirs();
        let err_path = paths.updates_dir().join(LAST_UPDATE_ERROR_FILE);
        write_last_update_error(&err_path, "locked libmpv-2.dll");

        // cleanup_post_update не должен стирать last_error.txt
        cleanup_post_update(&paths);
        assert_eq!(
            take_last_update_error(&paths).as_deref(),
            Some("locked libmpv-2.dll")
        );
        assert!(take_last_update_error(&paths).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_staging_root_supports_flat_and_nested_archive_layouts() {
        let root = temp_dir("layout");

        let flat = root.join("flat");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join("opvs.exe"), b"exe").unwrap();
        assert_eq!(resolve_portable_staging_root(&flat).unwrap(), flat);

        let nested = root.join("nested");
        let inner = nested.join("OPVS-v1.0.0-portable-win64");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("opvs.exe"), b"exe").unwrap();
        assert_eq!(resolve_portable_staging_root(&nested).unwrap(), inner);

        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(resolve_portable_staging_root(&empty).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
