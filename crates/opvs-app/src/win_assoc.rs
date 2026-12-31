use std::path::Path;

pub const APP_ICON_RES_ID: u16 = 100;

#[derive(Debug, Clone, Copy)]
pub struct FileAssocEntry {
    pub ext: &'static str,
    pub label: &'static str,
    pub icon_res_id: u16,
}

pub const SUPPORTED_MEDIA_ASSOCS: &[FileAssocEntry] = &[
    // Видео (ресурсы #101..=#106 в assets/opvs_icons.dll)
    FileAssocEntry {
        ext: "mkv",
        label: "OPVS MKV Video",
        icon_res_id: 101,
    },
    FileAssocEntry {
        ext: "mp4",
        label: "OPVS MP4 Video",
        icon_res_id: 102,
    },
    FileAssocEntry {
        ext: "avi",
        label: "OPVS AVI Video",
        icon_res_id: 103,
    },
    FileAssocEntry {
        ext: "webm",
        label: "OPVS WebM Video",
        icon_res_id: 104,
    },
    FileAssocEntry {
        ext: "mov",
        label: "OPVS MOV Video",
        icon_res_id: 105,
    },
    FileAssocEntry {
        ext: "ts",
        label: "OPVS TS Video",
        icon_res_id: 106,
    },
    FileAssocEntry {
        ext: "m4v",
        label: "OPVS M4V Video",
        icon_res_id: 102,
    },
    // Аудио (ресурсы #111..=#125 в assets/opvs_icons.dll)
    FileAssocEntry {
        ext: "flac",
        label: "OPVS FLAC Audio",
        icon_res_id: 111,
    },
    FileAssocEntry {
        ext: "mp3",
        label: "OPVS MP3 Audio",
        icon_res_id: 112,
    },
    FileAssocEntry {
        ext: "wav",
        label: "OPVS WAV Audio",
        icon_res_id: 113,
    },
    FileAssocEntry {
        ext: "ogg",
        label: "OPVS OGG Audio",
        icon_res_id: 114,
    },
    FileAssocEntry {
        ext: "opus",
        label: "OPVS Opus Audio",
        icon_res_id: 115,
    },
    FileAssocEntry {
        ext: "m4a",
        label: "OPVS M4A Audio",
        icon_res_id: 116,
    },
    FileAssocEntry {
        ext: "aac",
        label: "OPVS AAC Audio",
        icon_res_id: 117,
    },
    FileAssocEntry {
        ext: "alac",
        label: "OPVS ALAC Audio",
        icon_res_id: 118,
    },
    FileAssocEntry {
        ext: "aiff",
        label: "OPVS AIFF Audio",
        icon_res_id: 119,
    },
    FileAssocEntry {
        ext: "aif",
        label: "OPVS AIFF Audio",
        icon_res_id: 119,
    },
    FileAssocEntry {
        ext: "ape",
        label: "OPVS Monkey's Audio",
        icon_res_id: 120,
    },
    FileAssocEntry {
        ext: "wv",
        label: "OPVS WavPack Audio",
        icon_res_id: 121,
    },
    FileAssocEntry {
        ext: "mpc",
        label: "OPVS Musepack Audio",
        icon_res_id: 122,
    },
    FileAssocEntry {
        ext: "wma",
        label: "OPVS WMA Audio",
        icon_res_id: 123,
    },
    FileAssocEntry {
        ext: "dsf",
        label: "OPVS DSD Audio",
        icon_res_id: 124,
    },
    FileAssocEntry {
        ext: "dff",
        label: "OPVS DSD Audio",
        icon_res_id: 124,
    },
    FileAssocEntry {
        ext: "cue",
        label: "OPVS CUE Sheet",
        icon_res_id: 125,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssocSummary {
    pub registered_count: usize,
    pub custom_icons_count: usize,
}

fn clean_win_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    trimmed.replace('/', "\\")
}

pub fn prog_id_for_ext(ext: &str) -> String {
    format!(
        "OPVS.{}",
        ext.trim().trim_start_matches('.').to_ascii_uppercase()
    )
}

pub fn build_open_command(exe_path: &Path, force_portable_arg: bool) -> String {
    let clean = clean_win_path(exe_path);
    if force_portable_arg {
        format!("\"{clean}\" --portable \"%1\"")
    } else {
        format!("\"{clean}\" \"%1\"")
    }
}

fn icon_alias(ext: &str) -> Option<&'static str> {
    match ext {
        "aif" => Some("aiff"),
        "m4v" => Some("mp4"),
        "dff" => Some("dsf"),
        _ => None,
    }
}

pub fn icon_resource_id(ext: &str) -> Option<u16> {
    let low = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    SUPPORTED_MEDIA_ASSOCS
        .iter()
        .find(|e| e.ext == low)
        .map(|e| e.icon_res_id)
}

/// Подбирает путь к иконке для конкретного расширения:
/// 1) пользовательский оверрайд `assets/icons/<ext>.ico` (или алиас `aif -> aiff.ico`)
/// 2) встроенный ресурс из `assets/opvs_icons.dll,-<ID>`
/// 3) `assets/opvs.ico` или главная иконка `assets/opvs_icons.dll,-100`
/// 4) встроенная иконка ресурса `#0` из `opvs.exe`
pub fn resolve_icon_location(
    ext: &str,
    icons_dir: &Path,
    icon_pack_dll: &Path,
    app_icon: &Path,
    exe_path: &Path,
) -> (String, bool) {
    let low = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let direct = icons_dir.join(format!("{low}.ico"));
    if direct.is_file() {
        return (clean_win_path(&direct), true);
    }
    if let Some(alias) = icon_alias(&low) {
        let aliased = icons_dir.join(format!("{alias}.ico"));
        if aliased.is_file() {
            return (clean_win_path(&aliased), true);
        }
    }
    if icon_pack_dll.is_file() {
        if let Some(res_id) = icon_resource_id(&low) {
            return (format!("{},-{res_id}", clean_win_path(icon_pack_dll)), true);
        }
    }
    if app_icon.is_file() {
        return (clean_win_path(app_icon), false);
    }
    if icon_pack_dll.is_file() {
        return (
            format!("{},-{APP_ICON_RES_ID}", clean_win_path(icon_pack_dll)),
            false,
        );
    }
    (format!("{},0", clean_win_path(exe_path)), false)
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;

    use anyhow::{bail, Result};
    use tracing::info;
    use opvs_core::AppPaths;

    use super::{
        build_open_command, clean_win_path, prog_id_for_ext, resolve_icon_location, AssocSummary,
        APP_ICON_RES_ID, SUPPORTED_MEDIA_ASSOCS,
    };

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_CREATE_SUB_KEY: u32 = 0x0004;
    const KEY_WRITE: u32 = KEY_SET_VALUE | KEY_CREATE_SUB_KEY;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0x0000;
    const SW_SHOWNORMAL: i32 = 1;

    const CAPABILITIES_KEY: &str = r"Software\OPVS\Capabilities";
    const REGISTERED_APPS_KEY: &str = r"Software\RegisteredApplications";
    const REGISTERED_APP_NAME: &str = "OPVS";
    const APP_REG_KEY: &str = r"Software\Classes\Applications\opvs.exe";

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: isize, lp_value_name: *const u16) -> i32;
        fn RegDeleteTreeW(hkey: isize, lp_sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const c_void,
            dw_item2: *const c_void,
        );
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn reg_query_sz(subkey: &str, value_name: Option<&str>) -> Option<String> {
        let wide_key = to_wide_nul(subkey);
        let wide_val = value_name.map(to_wide_nul);
        let val_ptr = wide_val
            .as_ref()
            .map(|v| v.as_ptr())
            .unwrap_or(std::ptr::null());

        unsafe {
            let mut hkey: isize = 0;
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide_key.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            ) != ERROR_SUCCESS
            {
                return None;
            }
            let mut reg_type: u32 = 0;
            let mut cb_data: u32 = 0;
            let q1 = RegQueryValueExW(
                hkey,
                val_ptr,
                std::ptr::null_mut(),
                &mut reg_type,
                std::ptr::null_mut(),
                &mut cb_data,
            );
            if q1 != ERROR_SUCCESS || reg_type != REG_SZ || cb_data == 0 || cb_data > 4096 {
                let _ = RegCloseKey(hkey);
                return None;
            }
            let mut wide = vec![0u16; (cb_data as usize).div_ceil(2)];
            let mut read_bytes = (wide.len() * std::mem::size_of::<u16>()) as u32;
            let q2 = RegQueryValueExW(
                hkey,
                val_ptr,
                std::ptr::null_mut(),
                &mut reg_type,
                wide.as_mut_ptr().cast::<u8>(),
                &mut read_bytes,
            );
            let _ = RegCloseKey(hkey);
            if q2 != ERROR_SUCCESS {
                return None;
            }
            let len = (read_bytes as usize / 2).min(wide.len());
            let slice = &wide[..len];
            let nul = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Some(String::from_utf16_lossy(&slice[..nul]))
        }
    }

    fn has_user_choice(dot_ext: &str) -> bool {
        let legacy = format!(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{dot_ext}\UserChoice"
        );
        let latest = format!(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{dot_ext}\UserChoiceLatest\ProgId"
        );
        [legacy, latest].iter().any(|key| {
            reg_query_sz(key, Some("ProgId"))
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        })
    }

    fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<()> {
        let wide_key = to_wide_nul(subkey);
        let wide_val = value_name.map(to_wide_nul);
        let wide_data = to_wide_nul(data);

        unsafe {
            let mut hkey: isize = 0;
            let rc = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide_key.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                bail!("RegCreateKeyExW({subkey}) failed: {rc}");
            }
            let val_ptr = wide_val
                .as_ref()
                .map(|v| v.as_ptr())
                .unwrap_or(std::ptr::null());
            let set_rc = RegSetValueExW(
                hkey,
                val_ptr,
                0,
                REG_SZ,
                wide_data.as_ptr().cast::<u8>(),
                (wide_data.len() * std::mem::size_of::<u16>()) as u32,
            );
            let _ = RegCloseKey(hkey);
            if set_rc != ERROR_SUCCESS {
                bail!("RegSetValueExW({subkey}) failed: {set_rc}");
            }
        }
        Ok(())
    }

    fn reg_delete_value_if_exists(subkey: &str, value_name: &str) {
        let wide_key = to_wide_nul(subkey);
        let wide_val = to_wide_nul(value_name);
        unsafe {
            let mut hkey: isize = 0;
            let rc = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide_key.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            );
            if rc == ERROR_SUCCESS {
                let _ = RegDeleteValueW(hkey, wide_val.as_ptr());
                let _ = RegCloseKey(hkey);
            }
        }
    }

    fn reg_delete_tree_if_exists(subkey: &str) {
        let wide_key = to_wide_nul(subkey);
        unsafe {
            let rc = RegDeleteTreeW(HKEY_CURRENT_USER, wide_key.as_ptr());
            let _ = rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND;
        }
    }

    fn notify_shell_assoc_changed() {
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }

    pub fn is_registered() -> bool {
        let wide_key = to_wide_nul(REGISTERED_APPS_KEY);
        let wide_val = to_wide_nul(REGISTERED_APP_NAME);
        unsafe {
            let mut hkey: isize = 0;
            let rc = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide_key.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            );
            if rc != ERROR_SUCCESS {
                return false;
            }
            let qrc = RegQueryValueExW(
                hkey,
                wide_val.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            let _ = RegCloseKey(hkey);
            qrc == ERROR_SUCCESS
        }
    }

    pub fn register_file_associations(
        paths: &AppPaths,
        force_portable_arg: bool,
    ) -> Result<AssocSummary> {
        let exe_path = std::env::current_exe()?;
        let open_cmd = build_open_command(&exe_path, force_portable_arg);
        let icons_dir = paths.icons_dir();
        let icon_pack_dll = paths.icon_pack_dll_file();
        let app_icon = paths.app_icon_file();
        let app_icon_loc = if app_icon.is_file() {
            clean_win_path(&app_icon)
        } else if icon_pack_dll.is_file() {
            format!("{},-{APP_ICON_RES_ID}", clean_win_path(&icon_pack_dll))
        } else {
            format!("{},0", clean_win_path(&exe_path))
        };

        // 1. Запись Applications\opvs.exe для системного меню «Открыть с помощью»
        reg_set_sz(APP_REG_KEY, Some("FriendlyAppName"), "OPVS")?;
        reg_set_sz(&format!(r"{APP_REG_KEY}\DefaultIcon"), None, &app_icon_loc)?;
        reg_set_sz(
            &format!(r"{APP_REG_KEY}\shell\open\command"),
            None,
            &open_cmd,
        )?;

        // 2. Запись Capabilities для «Приложения по умолчанию» в Windows 10/11
        reg_set_sz(CAPABILITIES_KEY, Some("ApplicationName"), "OPVS")?;
        reg_set_sz(
            CAPABILITIES_KEY,
            Some("ApplicationDescription"),
            "OPVS — Studio Media Player & Watch Party",
        )?;
        reg_set_sz(CAPABILITIES_KEY, Some("ApplicationIcon"), &app_icon_loc)?;

        let mut custom_icons_count = 0usize;
        for entry in SUPPORTED_MEDIA_ASSOCS {
            let dot_ext = format!(".{}", entry.ext);
            let prog_id = prog_id_for_ext(entry.ext);
            let (icon_loc, is_custom) =
                resolve_icon_location(entry.ext, &icons_dir, &icon_pack_dll, &app_icon, &exe_path);
            if is_custom {
                custom_icons_count += 1;
            }

            let prog_key = format!(r"Software\Classes\{prog_id}");
            reg_set_sz(&prog_key, None, entry.label)?;
            reg_set_sz(&format!(r"{prog_key}\DefaultIcon"), None, &icon_loc)?;
            reg_set_sz(&format!(r"{prog_key}\shell\open"), None, "Open with OPVS")?;
            reg_set_sz(&format!(r"{prog_key}\shell\open\command"), None, &open_cmd)?;

            // Свободные форматы без UserChoice/чужого дефолта сразу отдаём OPVS
            let ext_key = format!(r"Software\Classes\{dot_ext}");
            if !has_user_choice(&dot_ext) {
                let cur_default = reg_query_sz(&ext_key, None).unwrap_or_default();
                if cur_default.trim().is_empty() || cur_default.starts_with("OPVS.") {
                    let _ = reg_set_sz(&ext_key, None, &prog_id);
                }
            }

            // Подвязываем расширение в OpenWithProgids, SupportedTypes и Capabilities\FileAssociations
            reg_set_sz(&format!(r"{ext_key}\OpenWithProgids"), Some(&prog_id), "")?;
            reg_set_sz(
                &format!(r"{APP_REG_KEY}\SupportedTypes"),
                Some(&dot_ext),
                "",
            )?;
            reg_set_sz(
                &format!(r"{CAPABILITIES_KEY}\FileAssociations"),
                Some(&dot_ext),
                &prog_id,
            )?;
        }

        // 3. Регистрируем приложение в RegisteredApplications
        reg_set_sz(
            REGISTERED_APPS_KEY,
            Some(REGISTERED_APP_NAME),
            CAPABILITIES_KEY,
        )?;

        notify_shell_assoc_changed();
        let summary = AssocSummary {
            registered_count: SUPPORTED_MEDIA_ASSOCS.len(),
            custom_icons_count,
        };
        info!(
            formats = summary.registered_count,
            custom_icons = summary.custom_icons_count,
            "Registered Windows HKCU file associations for OPVS"
        );
        Ok(summary)
    }

    pub fn unregister_file_associations() -> Result<()> {
        reg_delete_value_if_exists(REGISTERED_APPS_KEY, REGISTERED_APP_NAME);
        reg_delete_tree_if_exists(CAPABILITIES_KEY);
        reg_delete_tree_if_exists(APP_REG_KEY);

        for entry in SUPPORTED_MEDIA_ASSOCS {
            let dot_ext = format!(".{}", entry.ext);
            let prog_id = prog_id_for_ext(entry.ext);
            let ext_key = format!(r"Software\Classes\{dot_ext}");
            if reg_query_sz(&ext_key, None).as_deref() == Some(prog_id.as_str()) {
                reg_delete_value_if_exists(&ext_key, "");
            }
            reg_delete_value_if_exists(&format!(r"{ext_key}\OpenWithProgids"), &prog_id);
            reg_delete_tree_if_exists(&format!(r"Software\Classes\{prog_id}"));
        }

        notify_shell_assoc_changed();
        info!("Unregistered Windows HKCU file associations for OPVS");
        Ok(())
    }

    pub fn open_default_apps_settings() -> bool {
        let op = to_wide_nul("open");
        let uri = if is_registered() {
            format!("ms-settings:defaultapps?registeredAppUser={REGISTERED_APP_NAME}")
        } else {
            "ms-settings:defaultapps".to_string()
        };
        let target = to_wide_nul(&uri);
        let res = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        res > 32
    }
}

#[cfg(target_os = "windows")]
pub use imp::{
    is_registered, open_default_apps_settings, register_file_associations,
    unregister_file_associations,
};

#[cfg(not(target_os = "windows"))]
pub fn is_registered() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn register_file_associations(
    _paths: &opvs_core::AppPaths,
    _force_portable_arg: bool,
) -> anyhow::Result<AssocSummary> {
    Ok(AssocSummary {
        registered_count: 0,
        custom_icons_count: 0,
    })
}

#[cfg(not(target_os = "windows"))]
pub fn unregister_file_associations() -> anyhow::Result<()> {
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn open_default_apps_settings() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn prog_id_and_open_command_format_cleanly() {
        assert_eq!(prog_id_for_ext("flac"), "OPVS.FLAC");
        assert_eq!(prog_id_for_ext(".mp3"), "OPVS.MP3");
        assert_eq!(
            build_open_command(Path::new(r"\\?\D:\Apps\OPVS\opvs.exe"), false),
            r#""D:\Apps\OPVS\opvs.exe" "%1""#
        );
        assert_eq!(
            build_open_command(Path::new(r"D:\Apps\OPVS\opvs.exe"), true),
            r#""D:\Apps\OPVS\opvs.exe" --portable "%1""#
        );
    }

    #[test]
    fn icon_location_prefers_loose_override_then_dll_then_app_icon_then_exe() {
        let root = std::env::temp_dir().join(format!("opvs_assoc_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let icons_dir = root.join("icons");
        fs::create_dir_all(&icons_dir).unwrap();

        let mp3_ico = icons_dir.join("mp3.ico");
        let aiff_ico = icons_dir.join("aiff.ico");
        let pack_dll = root.join("opvs_icons.dll");
        let app_ico = root.join("opvs.ico");
        let exe = PathBuf::from(r"C:\OPVS\opvs.exe");

        fs::write(&mp3_ico, b"ico").unwrap();
        fs::write(&aiff_ico, b"ico").unwrap();
        fs::write(&pack_dll, b"dll").unwrap();
        fs::write(&app_ico, b"ico").unwrap();

        // 1. Пользовательский .ico в assets/icons/ имеет высший приоритет
        let (loc_mp3, custom_mp3) =
            resolve_icon_location("mp3", &icons_dir, &pack_dll, &app_ico, &exe);
        assert!(custom_mp3);
        assert!(loc_mp3.ends_with(r"\icons\mp3.ico"));

        // 2. Алиас aif -> aiff.ico
        let (loc_aif, custom_aif) =
            resolve_icon_location("aif", &icons_dir, &pack_dll, &app_ico, &exe);
        assert!(custom_aif);
        assert!(loc_aif.ends_with(r"\icons\aiff.ico"));

        // 3. Ресурсная DLL opvs_icons.dll,-<ID> (включая алиас dff -> #124 и m4v -> #102)
        let (loc_flac, custom_flac) =
            resolve_icon_location("flac", &icons_dir, &pack_dll, &app_ico, &exe);
        assert!(custom_flac);
        assert!(loc_flac.ends_with(r"\opvs_icons.dll,-111"));

        let (loc_dff, custom_dff) =
            resolve_icon_location("dff", &icons_dir, &pack_dll, &app_ico, &exe);
        assert!(custom_dff);
        assert!(loc_dff.ends_with(r"\opvs_icons.dll,-124"));

        let (loc_m4v, custom_m4v) =
            resolve_icon_location("m4v", &icons_dir, &pack_dll, &app_ico, &exe);
        assert!(custom_m4v);
        assert!(loc_m4v.ends_with(r"\opvs_icons.dll,-102"));

        // 4. Без DLL — фолбэк на opvs.ico
        let missing_dll = root.join("missing.dll");
        let (loc_mkv, custom_mkv) =
            resolve_icon_location("mkv", &icons_dir, &missing_dll, &app_ico, &exe);
        assert!(!custom_mkv);
        assert!(loc_mkv.ends_with(r"\opvs.ico"));

        // 5. Без DLL и без opvs.ico — фолбэк на opvs.exe,0
        let missing_ico = root.join("missing.ico");
        let (loc_exe, custom_exe) =
            resolve_icon_location("mkv", &icons_dir, &missing_dll, &missing_ico, &exe);
        assert!(!custom_exe);
        assert_eq!(loc_exe, r"C:\OPVS\opvs.exe,0");

        let _ = fs::remove_dir_all(&root);
    }
}
