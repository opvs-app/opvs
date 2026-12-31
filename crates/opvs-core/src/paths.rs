use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Режим хранения пользовательских данных OPVS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    /// Запуск из дерева исходников (`cargo run` / `target/{debug,release}` рядом с `Cargo.toml`).
    Dev,
    /// Портативный режим (`--portable`, маркер `portable.flag` или локальный `opvs_config.json` рядом с `.exe`).
    Portable,
    /// Установленное приложение Windows (`%APPDATA%\OPVS` для настроек, `%LOCALAPPDATA%\OPVS` для кэша).
    Installed,
}

impl StorageMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Portable => "portable",
            Self::Installed => "installed",
        }
    }
}

/// Централизованная карта путей OPVS, независимая от текущей рабочей директории (`cwd`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub mode: StorageMode,
    /// Папка с read-only ресурсами поставки (`assets/`, встроенные `data/extensions/`, `data/themes/`).
    pub resource_dir: PathBuf,
    /// Папка пользовательских конфигов и баз (`opvs_config.json`, `opvs_library.json`, `opvs_autoeq_cache.json`).
    pub config_dir: PathBuf,
    /// Записываемая рабочая папка `data` (`adblock/`, `thumb_cache/`, `webview_profile*`).
    pub data_dir: PathBuf,
    /// Папка пользовательских скинов.
    pub user_themes_dir: PathBuf,
    /// Папка встроенных скинов из комплекта поставки (в Dev/Portable совпадает с `user_themes_dir`).
    pub bundled_themes_dir: PathBuf,
    /// Папка внешних Luau-плагинов.
    pub plugins_dir: PathBuf,
    /// Папка нативных бинарных ресурсов (`libmpv-2.dll`, `opvs.ico`, `icons/`, `yt-dlp.exe`).
    pub assets_dir: PathBuf,
}

const PORTABLE_MARKERS: &[&str] = &[
    "portable.flag",
    "portable.txt",
    ".portable",
    "opvs_config.json",
];

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    match raw.strip_prefix(r"\\?\") {
        Some(clean) => PathBuf::from(clean),
        None => path,
    }
}

fn is_workspace_root(dir: &Path) -> bool {
    dir.join("Cargo.toml").is_file()
        && dir
            .join("crates")
            .join("opvs-app")
            .join("Cargo.toml")
            .is_file()
}

fn detect_workspace_root(exe_dir: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    // 1. Проверяем предков exe_dir (классический запуск `target/debug/opvs.exe` или `target/release/opvs.exe`)
    let mut cur = Some(exe_dir);
    for _ in 0..4 {
        if let Some(dir) = cur {
            if is_workspace_root(dir) {
                return Some(strip_verbatim_prefix(dir.to_path_buf()));
            }
            cur = dir.parent();
        } else {
            break;
        }
    }

    // 2. Фолбэк на текущую рабочую папку (например, кастомный `CARGO_TARGET_DIR`)
    if let Some(dir) = cwd {
        if is_workspace_root(dir) {
            return Some(strip_verbatim_prefix(dir.to_path_buf()));
        }
    }

    None
}

fn has_portable_marker(exe_dir: &Path) -> bool {
    PORTABLE_MARKERS
        .iter()
        .any(|name| exe_dir.join(name).is_file())
}

impl AppPaths {
    /// Определяет пути из реального окружения процесса (`current_exe`, `current_dir`, `APPDATA`, `LOCALAPPDATA`).
    pub fn resolve(force_portable: bool) -> Self {
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .map(strip_verbatim_prefix)
            .unwrap_or_else(|| PathBuf::from("."));
        let cwd = env::current_dir().ok().map(strip_verbatim_prefix);
        let roaming = env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(strip_verbatim_prefix);
        let local = env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(strip_verbatim_prefix);

        Self::resolve_with(
            &exe_dir,
            cwd.as_deref(),
            roaming.as_deref(),
            local.as_deref(),
            force_portable,
        )
    }

    /// Детерминированный резолвер путей (для модульных тестов и предсказуемой логики).
    pub fn resolve_with(
        exe_dir: &Path,
        cwd: Option<&Path>,
        roaming_appdata: Option<&Path>,
        local_appdata: Option<&Path>,
        force_portable: bool,
    ) -> Self {
        let exe_clean = strip_verbatim_prefix(exe_dir.to_path_buf());

        if !force_portable {
            if let Some(ws_root) = detect_workspace_root(&exe_clean, cwd) {
                let data_dir = ws_root.join("data");
                let themes_dir = data_dir.join("themes");
                return Self {
                    mode: StorageMode::Dev,
                    resource_dir: ws_root.clone(),
                    config_dir: ws_root.clone(),
                    data_dir,
                    user_themes_dir: themes_dir.clone(),
                    bundled_themes_dir: themes_dir,
                    plugins_dir: ws_root.join("plugins"),
                    assets_dir: ws_root.join("assets"),
                };
            }
        }

        if force_portable || has_portable_marker(&exe_clean) {
            let data_dir = exe_clean.join("data");
            let themes_dir = data_dir.join("themes");
            return Self {
                mode: StorageMode::Portable,
                resource_dir: exe_clean.clone(),
                config_dir: exe_clean.clone(),
                data_dir,
                user_themes_dir: themes_dir.clone(),
                bundled_themes_dir: themes_dir,
                plugins_dir: exe_clean.join("plugins"),
                assets_dir: exe_clean.join("assets"),
            };
        }

        let roaming_root = roaming_appdata
            .map(|p| strip_verbatim_prefix(p.to_path_buf()).join("OPVS"))
            .unwrap_or_else(|| exe_clean.clone());
        let local_root = local_appdata
            .map(|p| strip_verbatim_prefix(p.to_path_buf()).join("OPVS"))
            .unwrap_or_else(|| roaming_root.clone());

        Self {
            mode: StorageMode::Installed,
            resource_dir: exe_clean.clone(),
            config_dir: roaming_root.clone(),
            data_dir: local_root.join("data"),
            user_themes_dir: roaming_root.join("themes"),
            bundled_themes_dir: exe_clean.join("data").join("themes"),
            plugins_dir: local_root.join("plugins"),
            assets_dir: exe_clean.join("assets"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("opvs_config.json")
    }

    pub fn library_file(&self) -> PathBuf {
        self.config_dir.join("opvs_library.json")
    }

    pub fn autoeq_cache_file(&self) -> PathBuf {
        self.config_dir.join("opvs_autoeq_cache.json")
    }

    pub fn thumb_cache_dir(&self) -> PathBuf {
        self.data_dir.join("thumb_cache")
    }

    pub fn app_icon_file(&self) -> PathBuf {
        self.assets_dir.join("opvs.ico")
    }

    pub fn icons_dir(&self) -> PathBuf {
        self.assets_dir.join("icons")
    }

    pub fn icon_pack_dll_file(&self) -> PathBuf {
        self.assets_dir.join("opvs_icons.dll")
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.data_dir.join("updates")
    }

    pub fn updates_staging_dir(&self) -> PathBuf {
        self.updates_dir().join("staging")
    }

    pub fn updates_rollback_dir(&self) -> PathBuf {
        self.updates_dir().join("rollback")
    }

    pub fn catalog_cache_file(&self) -> PathBuf {
        self.updates_dir().join("catalog_cache.json")
    }

    pub fn catalog_state_file(&self) -> PathBuf {
        self.config_dir.join("opvs_catalog_state.json")
    }

    pub fn is_portable(&self) -> bool {
        self.mode == StorageMode::Portable
    }

    /// Создаёт записываемые рабочие директории при их отсутствии
    /// и в режиме `Installed` переносит встроенные плагины из `{app}\plugins`.
    pub fn ensure_writable_dirs(&self) {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.thumb_cache_dir(),
            &self.user_themes_dir,
            &self.plugins_dir,
        ] {
            let _ = fs::create_dir_all(dir);
        }

        if self.mode == StorageMode::Installed {
            let bundled_plugins = self.resource_dir.join("plugins");
            if bundled_plugins != self.plugins_dir && bundled_plugins.is_dir() {
                if let Ok(entries) = fs::read_dir(&bundled_plugins) {
                    for entry in entries.flatten() {
                        let src_dir = entry.path();
                        if src_dir.is_dir() && src_dir.join("plugin.toml").is_file() {
                            let dst_dir = self.plugins_dir.join(entry.file_name());
                            if !dst_dir.join("plugin.toml").is_file() {
                                copy_dir_missing_files(&src_dir, &dst_dir);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn copy_dir_missing_files(src: &Path, dst: &Path) {
    let Ok(entries) = fs::read_dir(src) else {
        return;
    };
    let _ = fs::create_dir_all(dst);
    for entry in entries.flatten() {
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_missing_files(&path, &target);
        } else if path.is_file() && !target.exists() {
            let _ = fs::copy(&path, &target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("opvs_paths_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_dev_mode_from_target_dir_even_with_foreign_cwd() {
        let root = temp_root("dev");
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::create_dir_all(root.join("crates").join("opvs-app")).unwrap();
        fs::write(
            root.join("crates").join("opvs-app").join("Cargo.toml"),
            "[package]\nname = \"opvs-app\"\n",
        )
        .unwrap();
        let exe_dir = root.join("target").join("debug");
        fs::create_dir_all(&exe_dir).unwrap();

        let foreign_cwd = Path::new(r"D:\Movies");
        let paths = AppPaths::resolve_with(&exe_dir, Some(foreign_cwd), None, None, false);
        assert_eq!(paths.mode, StorageMode::Dev);
        assert_eq!(paths.config_file(), root.join("opvs_config.json"));
        assert_eq!(paths.data_dir, root.join("data"));
        assert_eq!(paths.assets_dir, root.join("assets"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_portable_mode_via_flag_or_marker_file() {
        let root = temp_root("portable");
        let roaming = root.join("roaming");
        let local = root.join("local");
        let app_dir = root.join("OPVS_Portable");
        fs::create_dir_all(&app_dir).unwrap();

        // Без маркера -> Installed
        let installed = AppPaths::resolve_with(&app_dir, None, Some(&roaming), Some(&local), false);
        assert_eq!(installed.mode, StorageMode::Installed);
        assert_eq!(
            installed.config_file(),
            roaming.join("OPVS").join("opvs_config.json")
        );
        assert_eq!(installed.data_dir, local.join("OPVS").join("data"));
        assert_eq!(
            installed.user_themes_dir,
            roaming.join("OPVS").join("themes")
        );
        assert_eq!(
            installed.bundled_themes_dir,
            app_dir.join("data").join("themes")
        );
        assert_eq!(installed.assets_dir, app_dir.join("assets"));
        assert_eq!(
            installed.icon_pack_dll_file(),
            app_dir.join("assets").join("opvs_icons.dll")
        );
        assert_eq!(
            installed.updates_dir(),
            local.join("OPVS").join("data").join("updates")
        );
        assert_eq!(
            installed.updates_staging_dir(),
            local
                .join("OPVS")
                .join("data")
                .join("updates")
                .join("staging")
        );
        assert_eq!(
            installed.updates_rollback_dir(),
            local
                .join("OPVS")
                .join("data")
                .join("updates")
                .join("rollback")
        );
        assert_eq!(
            installed.catalog_cache_file(),
            local
                .join("OPVS")
                .join("data")
                .join("updates")
                .join("catalog_cache.json")
        );
        assert_eq!(
            installed.catalog_state_file(),
            roaming.join("OPVS").join("opvs_catalog_state.json")
        );

        // Принудительный CLI-флаг `--portable`
        let forced = AppPaths::resolve_with(&app_dir, None, Some(&roaming), Some(&local), true);
        assert_eq!(forced.mode, StorageMode::Portable);
        assert_eq!(forced.config_file(), app_dir.join("opvs_config.json"));
        assert_eq!(forced.data_dir, app_dir.join("data"));

        // Маркер `portable.flag` рядом с бинарником
        fs::write(app_dir.join("portable.flag"), b"").unwrap();
        let by_file = AppPaths::resolve_with(&app_dir, None, Some(&roaming), Some(&local), false);
        assert_eq!(by_file.mode, StorageMode::Portable);
        assert_eq!(by_file.library_file(), app_dir.join("opvs_library.json"));
        assert_eq!(by_file.plugins_dir, app_dir.join("plugins"));
        assert_eq!(by_file.updates_dir(), app_dir.join("data").join("updates"));
        assert_eq!(
            by_file.catalog_cache_file(),
            app_dir
                .join("data")
                .join("updates")
                .join("catalog_cache.json")
        );
        assert_eq!(
            by_file.catalog_state_file(),
            app_dir.join("opvs_catalog_state.json")
        );

        let _ = fs::remove_dir_all(&root);
    }
}
