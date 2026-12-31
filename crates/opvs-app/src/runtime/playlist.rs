use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mod_library::indexer::{is_empty_htoa_audio, path_key};
use mod_library::{folder_group_info, LibraryEntry};
use opvs_core::SearchCancel;
use opvs_ui::{
    ControlState, MainWindow, PlaylistState, PlaylistTabItem, PlaylistTrackItem, PlaylistWindow,
};
use slint::{
    ComponentHandle, Model, ModelRc, PhysicalPosition, PhysicalSize, Timer, VecModel, Weak,
};
use tracing::error;

use super::playback::{open_media_path, open_media_path_keep_playlist, play_active_cue_track};
use super::ui_sync::{persist_app_config_now, sync_library_ui};
use crate::win_drop::{self, PopupMenuItem, WinRect};
use crate::{format_time, has_ext, AppState, AUDIO_EXTS, MEDIA_EXTS, SUB_EXTS};

const PLAYLIST_WIN_TITLE: &str = "OPVS Playlist";
const PLAYLIST_SNAP_LOGICAL_PX: i32 = 22;

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

fn temp_playlist_label(en: bool) -> &'static str {
    if en {
        "Current"
    } else {
        "Текущий"
    }
}

fn for_both_ps<F>(ui_weak: &Weak<MainWindow>, pl_weak: &Weak<PlaylistWindow>, mut f: F)
where
    F: FnMut(PlaylistState<'_>),
{
    if let Some(ui) = ui_weak.upgrade() {
        f(ui.global::<PlaylistState>());
    }
    if let Some(pl) = pl_weak.upgrade() {
        f(pl.global::<PlaylistState>());
    }
}

fn open_playlist_editor(
    ui: &MainWindow,
    pl: &PlaylistWindow,
    mode: i32,
    target_id: &str,
    initial_text: &str,
) {
    for ps in [ui.global::<PlaylistState>(), pl.global::<PlaylistState>()] {
        ps.set_editor_target_id(target_id.into());
        ps.set_editor_text(initial_text.into());
        ps.set_editor_mode(mode);
    }
}

fn reset_playlist_editor(ui_weak: &Weak<MainWindow>, pl_weak: &Weak<PlaylistWindow>) {
    for_both_ps(ui_weak, pl_weak, |ps| {
        ps.set_editor_mode(0);
        ps.set_editor_target_id("".into());
        ps.set_editor_text("".into());
    });
}

/// Копирует текущие цвета, скругления, текстуру скина и язык из `MainWindow` в откреплённое окно плейлиста.
pub(crate) fn sync_playlist_window_theme(main_ui: &MainWindow, pl_ui: &PlaylistWindow) {
    crate::skins::sync_theme_to_playlist(main_ui, pl_ui);
}

/// Точечно обновляет модель плейлиста без `set_vec` (`model_reset`), чтобы не сбрасывать скролл.
fn patch_playlist_model(model: &VecModel<PlaylistTrackItem>, next: Vec<PlaylistTrackItem>) {
    let old_len = model.row_count();
    let new_len = next.len();
    let common = old_len.min(new_len);
    let mut iter = next.into_iter();

    for i in 0..common {
        if let Some(item) = iter.next() {
            if model.row_data(i).as_ref() != Some(&item) {
                model.set_row_data(i, item);
            }
        }
    }
    if new_len > old_len {
        for item in iter {
            model.push(item);
        }
    } else if old_len > new_len {
        for i in (new_len..old_len).rev() {
            model.remove(i);
        }
    }
}

/// Обновляет общую модель вкладок плейлистов на месте для обоих окон.
fn sync_playlist_tabs(
    main_ps: &PlaylistState<'_>,
    pl_ps: Option<&PlaylistState<'_>>,
    next: Vec<PlaylistTabItem>,
) {
    let tabs_rc = main_ps.get_tabs();
    if let Some(vm) = tabs_rc.as_any().downcast_ref::<VecModel<PlaylistTabItem>>() {
        let old_len = vm.row_count();
        let new_len = next.len();
        let common = old_len.min(new_len);
        let mut iter = next.into_iter();

        for i in 0..common {
            if let Some(item) = iter.next() {
                if vm.row_data(i).as_ref() != Some(&item) {
                    vm.set_row_data(i, item);
                }
            }
        }
        if new_len > old_len {
            for item in iter {
                vm.push(item);
            }
        } else if old_len > new_len {
            for i in (new_len..old_len).rev() {
                vm.remove(i);
            }
        }
        if let Some(pl) = pl_ps {
            if pl
                .get_tabs()
                .as_any()
                .downcast_ref::<VecModel<PlaylistTabItem>>()
                .is_none()
            {
                pl.set_tabs(tabs_rc);
            }
        }
    } else {
        let shared = ModelRc::from(Rc::new(VecModel::from(next)));
        main_ps.set_tabs(shared.clone());
        if let Some(pl) = pl_ps {
            pl.set_tabs(shared);
        }
    }
}

struct FolderRun {
    key: String,
    name: String,
    start: usize,
    len: usize,
    has_active: bool,
}

fn build_playlist_rows(
    queue: &[LibraryEntry],
    active_key: &str,
    watched_keys: Option<&HashSet<String>>,
    collapsed: impl Fn(&str) -> bool,
) -> (Vec<PlaylistTrackItem>, usize) {
    if queue.is_empty() {
        return (Vec::new(), 0);
    }

    let mut runs: Vec<FolderRun> = Vec::new();
    for (i, entry) in queue.iter().enumerate() {
        let (gkey, gname) = folder_group_info(&entry.path);
        let is_active = !active_key.is_empty() && path_key(&entry.path) == active_key;
        if let Some(last) = runs.last_mut().filter(|r| r.key == gkey) {
            last.len += 1;
            last.has_active |= is_active;
        } else {
            runs.push(FolderRun {
                key: gkey,
                name: gname,
                start: i,
                len: 1,
                has_active: is_active,
            });
        }
    }

    let show_groups =
        runs.len() >= 2 || (runs.len() == 1 && !runs[0].key.is_empty() && queue.len() > 1);
    let distinct_folders: HashSet<&str> = runs
        .iter()
        .filter(|r| !r.key.is_empty())
        .map(|r| r.key.as_str())
        .collect();

    let mut rows = Vec::with_capacity(queue.len() + if show_groups { runs.len() } else { 0 });
    for run in &runs {
        let is_collapsed = show_groups && !run.key.is_empty() && collapsed(&run.key);
        if show_groups && !run.key.is_empty() {
            rows.push(PlaylistTrackItem {
                is_group: true,
                group_key: run.key.clone().into(),
                group_count: run.len as i32,
                group_collapsed: is_collapsed,
                index: -1,
                number: "".into(),
                title: run.name.clone().into(),
                subtitle: "".into(),
                duration: "".into(),
                is_audio: false,
                active: run.has_active,
                can_watch: false,
                watched: false,
            });
        }
        if is_collapsed {
            continue;
        }
        for offset in 0..run.len {
            let abs_idx = run.start + offset;
            let e = &queue[abs_idx];
            let p = Path::new(&e.path);
            let is_audio = has_ext(p, AUDIO_EXTS);
            let clean_title = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| e.title.clone());
            let num = if show_groups && !run.key.is_empty() {
                offset + 1
            } else {
                abs_idx + 1
            };
            let dur = if e.duration > 0.0 {
                format_time(e.duration)
            } else {
                String::new()
            };
            let entry_key = path_key(&e.path);
            let is_active = !active_key.is_empty() && entry_key == active_key;
            let can_watch = !is_audio && watched_keys.is_some();
            let watched = can_watch && watched_keys.is_some_and(|set| set.contains(&entry_key));
            rows.push(PlaylistTrackItem {
                is_group: false,
                group_key: if show_groups {
                    run.key.clone().into()
                } else {
                    "".into()
                },
                group_count: 0,
                group_collapsed: false,
                index: abs_idx as i32,
                number: format!("{:02}", num).into(),
                title: clean_title.into(),
                subtitle: if show_groups && !run.key.is_empty() {
                    "".into()
                } else {
                    run.name.clone().into()
                },
                duration: dur.into(),
                is_audio,
                active: is_active,
                can_watch,
                watched,
            });
        }
    }

    (rows, distinct_folders.len())
}

/// Обновляет индикатор воспроизведения в шапке плейлиста (на обоих окнах).
pub(crate) fn sync_playlist_playing(ui: &MainWindow, st: &AppState, playing: bool) {
    let main_ps = ui.global::<PlaylistState>();
    if main_ps.get_is_playing() != playing {
        main_ps.set_is_playing(playing);
    }
    if let Some(pl) = st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        let pl_ps = pl.global::<PlaylistState>();
        if pl_ps.get_is_playing() != playing {
            pl_ps.set_is_playing(playing);
        }
    }
}

/// Синхронизирует громкость, потолок и мьют в откреплённом окне плейлиста (на обоих окнах).
pub(crate) fn sync_playlist_audio(ui: &MainWindow, st: &AppState, volume: f32, muted: bool) {
    let vmax = st.volume_max.get().clamp(50.0, 130.0);
    let clamped = volume.clamp(0.0, vmax);
    let main_ps = ui.global::<PlaylistState>();
    if (main_ps.get_volume_max() - vmax).abs() > 0.1 {
        main_ps.set_volume_max(vmax);
    }
    if (main_ps.get_volume() - clamped).abs() > 0.1 {
        main_ps.set_volume(clamped);
    }
    if main_ps.get_is_muted() != muted {
        main_ps.set_is_muted(muted);
    }
    if let Some(pl) = st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        let pl_ps = pl.global::<PlaylistState>();
        if (pl_ps.get_volume_max() - vmax).abs() > 0.1 {
            pl_ps.set_volume_max(vmax);
        }
        if (pl_ps.get_volume() - clamped).abs() > 0.1 {
            pl_ps.set_volume(clamped);
        }
        if pl_ps.get_is_muted() != muted {
            pl_ps.set_is_muted(muted);
        }
    }
}

/// Синхронизирует единую модель плейлиста (`.cue`-альбом либо «Текущий» / сохранённые плейлисты с группами папок).
pub(crate) fn sync_playlist_ui(ui: &MainWindow, st: &AppState) {
    super::plugins::notify_plugins_playlist_updated(st, false);
    let en = is_en(st);
    let temp_label = temp_playlist_label(en);
    let active_is_temp = st.library_store.is_active_playlist_temp();
    let tabs: Vec<PlaylistTabItem> = st
        .library_store
        .playlist_summaries(temp_label)
        .into_iter()
        .map(|s| PlaylistTabItem {
            id: s.id.into(),
            name: s.name.into(),
            count: s.count as i32,
            is_temp: s.is_temp,
            active: s.active,
        })
        .collect();

    let (header, is_cue, track_count, items) = if let Some(cue) = st.active_cue.borrow().as_ref() {
        let title = if !cue.sheet.title.trim().is_empty() {
            cue.sheet.title.clone()
        } else if en {
            "CUE Album".to_string()
        } else {
            "Альбом (CUE)".to_string()
        };
        let list: Vec<PlaylistTrackItem> = cue
            .sheet
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| PlaylistTrackItem {
                is_group: false,
                group_key: "".into(),
                group_count: 0,
                group_collapsed: false,
                index: i as i32,
                number: format!("{:02}", t.number).into(),
                title: if !t.title.is_empty() {
                    t.title.clone()
                } else {
                    format!("Track {:02}", t.number)
                }
                .into(),
                subtitle: t.performer.clone().into(),
                duration: t.duration_sec.map(format_time).unwrap_or_default().into(),
                is_audio: true,
                active: i == cue.current_index,
                can_watch: false,
                watched: false,
            })
            .collect();
        let count = list.len();
        (title, true, count, list)
    } else {
        let current_path = st.current_path.borrow().clone();
        let active_key = if current_path.is_empty() {
            String::new()
        } else {
            path_key(&current_path)
        };
        let (_, queue, _) = st.library_store.snapshot();
        let count = queue.len();
        let watched_keys = super::plugins::watched_snapshot(st);
        let (list, distinct_folders) =
            build_playlist_rows(&queue, &active_key, watched_keys.as_ref(), |fk| {
                st.library_store.is_group_collapsed(fk)
            });

        let header = if let Some(saved_name) = st.library_store.active_playlist_name() {
            saved_name
        } else if distinct_folders >= 2 {
            temp_label.to_string()
        } else {
            let saved_title = st.library_store.temp_playlist_title();
            let runtime_title = st.playlist_title.borrow().clone();
            let candidate = if !saved_title.is_empty() {
                saved_title
            } else {
                runtime_title
            };
            if !candidate.is_empty() && !queue.is_empty() {
                candidate
            } else if let Some(first) = queue.first() {
                let (_, gname) = folder_group_info(&first.path);
                if !gname.is_empty() {
                    gname
                } else {
                    temp_label.to_string()
                }
            } else {
                temp_label.to_string()
            }
        };

        (header, false, count, list)
    };

    patch_playlist_model(&st.playlist_model, items);

    let vmax = st.volume_max.get().clamp(50.0, 130.0);
    let vol = ui.get_volume().clamp(0.0, vmax);
    let muted = ui.get_is_muted();
    let playing = ui.get_is_playing();
    let main_ps = ui.global::<PlaylistState>();
    let pl_win = st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade());
    let pl_ps = pl_win.as_ref().map(|p| p.global::<PlaylistState>());

    sync_playlist_tabs(&main_ps, pl_ps.as_ref(), tabs);

    main_ps.set_header_title(header.clone().into());
    main_ps.set_is_cue_mode(is_cue);
    main_ps.set_track_count(track_count as i32);
    main_ps.set_active_is_temp(active_is_temp);
    main_ps.set_is_playing(playing);
    main_ps.set_volume_max(vmax);
    main_ps.set_volume(vol);
    main_ps.set_is_muted(muted);

    if let Some(ps) = pl_ps {
        ps.set_header_title(header.into());
        ps.set_is_cue_mode(is_cue);
        ps.set_track_count(track_count as i32);
        ps.set_active_is_temp(active_is_temp);
        ps.set_is_playing(playing);
        ps.set_volume_max(vmax);
        ps.set_volume(vol);
        ps.set_is_muted(muted);
    }
}

fn capture_playlist_window_layout(pl: &PlaylistWindow, st: &AppState) {
    let ps = pl.global::<PlaylistState>();
    let mut layout = st.ui_layout.borrow_mut();
    let entry = &mut layout.playlist_window;
    entry.pinned = ps.get_is_pinned();
    let raw_op = ps.get_opacity_pct();
    entry.opacity_pct = if raw_op.is_finite() {
        raw_op.clamp(25.0, 100.0)
    } else {
        opvs_core::config::DEFAULT_FLOATING_OPACITY_PCT
    };
    let win = pl.window();
    if !win.is_minimized() {
        let sz = win.size();
        let pos = win.position();
        if (240..=7680).contains(&sz.width)
            && (180..=4320).contains(&sz.height)
            && (-4000..=8000).contains(&pos.x)
            && (-2000..=4000).contains(&pos.y)
        {
            entry.geometry.width = sz.width;
            entry.geometry.height = sz.height;
            entry.geometry.x = Some(pos.x);
            entry.geometry.y = Some(pos.y);
            entry.geometry.maximized = false;
        }
    }
}

fn restore_or_position_playlist_window(ui: &MainWindow, pl: &PlaylistWindow, st: &AppState) {
    let saved = st.ui_layout.borrow().playlist_window.clone();
    let scale = ui.window().scale_factor().max(0.5);
    let work = win_drop::main_monitor_work_area();

    let (has_saved_size, raw_pw, raw_ph) = if let Some((w, h)) = saved.valid_size() {
        (true, w as i32, h as i32)
    } else {
        let sz = pl.window().size();
        (
            false,
            if sz.width >= 200 {
                sz.width as i32
            } else {
                (360.0 * scale).round() as i32
            },
            if sz.height >= 160 {
                sz.height as i32
            } else {
                (460.0 * scale).round() as i32
            },
        )
    };

    let (pw, ph) = match work {
        Some(w) => (
            raw_pw.min(w.width().max(240)),
            raw_ph.min(w.height().max(180)),
        ),
        None => (raw_pw, raw_ph),
    };
    if has_saved_size || pw != raw_pw || ph != raw_ph {
        pl.window()
            .set_size(PhysicalSize::new(pw.max(1) as u32, ph.max(1) as u32));
    }

    if let Some((sx, sy)) = saved.valid_position() {
        let (cx, cy) = match work {
            Some(w) => win_drop::clamp_rect_to_work_area(sx, sy, pw, ph, w),
            None => (sx, sy),
        };
        pl.window().set_position(PhysicalPosition::new(cx, cy));
    } else {
        let mp = ui.window().position();
        let ms = ui.window().size();
        let main_rect = WinRect {
            left: mp.x,
            top: mp.y,
            right: mp.x + ms.width as i32,
            bottom: mp.y + ms.height as i32,
        };
        let top_off = (56.0 * scale).round() as i32;
        let inner_margin = (14.0 * scale).round() as i32;
        let (x, y) =
            win_drop::place_floating_in_work_area(main_rect, pw, ph, top_off, inner_margin, work);
        pl.window().set_position(PhysicalPosition::new(x, y));
    }
}

fn setup_floating_playlist_window(
    opacity_pct: f32,
    topmost: bool,
    drop_tx: Sender<Vec<PathBuf>>,
    ui_wake: Weak<MainWindow>,
) {
    let alpha = ((opacity_pct.clamp(25.0, 100.0) / 100.0) * 255.0).round() as u8;
    let apply = move || {
        let tx = drop_tx.clone();
        let wake = ui_wake.clone();
        let on_drop: Box<dyn Fn(Vec<PathBuf>) + Send + Sync + 'static> = Box::new(move |paths| {
            if tx.send(paths).is_ok() {
                let wake = wake.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = wake.upgrade() {
                        ui.window().request_redraw();
                    }
                });
            }
        });
        let attached = win_drop::attach_floating_window(
            PLAYLIST_WIN_TITLE,
            PLAYLIST_SNAP_LOGICAL_PX,
            true,
            Some(on_drop),
        );
        let _ = win_drop::set_window_opacity_by_title(PLAYLIST_WIN_TITLE, alpha);
        let _ = win_drop::set_window_topmost_by_title(PLAYLIST_WIN_TITLE, topmost);
        win_drop::sync_floating_dock_state(PLAYLIST_WIN_TITLE);
        attached
    };
    if !apply() {
        Timer::single_shot(Duration::from_millis(90), move || {
            let _ = apply();
        });
    }
}

fn show_floating_playlist(
    ui: &MainWindow,
    pl: &PlaylistWindow,
    floating_visible: &Cell<bool>,
    st: &AppState,
    drop_tx: &Sender<Vec<PathBuf>>,
) {
    sync_playlist_window_theme(ui, pl);
    sync_playlist_ui(ui, st);

    let main_ps = ui.global::<PlaylistState>();
    let pl_ps = pl.global::<PlaylistState>();
    let opacity = main_ps.get_opacity_pct();
    let pinned = main_ps.get_is_pinned();
    pl_ps.set_opacity_pct(opacity);
    pl_ps.set_is_pinned(pinned);
    main_ps.set_is_detached(true);
    pl_ps.set_is_detached(true);
    main_ps.set_inline_hidden(false);
    pl_ps.set_inline_hidden(false);

    restore_or_position_playlist_window(ui, pl, st);

    if pl.show().is_ok() {
        floating_visible.set(true);
        main_ps.set_is_visible(true);
        pl_ps.set_is_visible(true);
        setup_floating_playlist_window(opacity, pinned, drop_tx.clone(), ui.as_weak());
    }
}

fn hide_floating_playlist(
    ui: &MainWindow,
    pl: &PlaylistWindow,
    floating_visible: &Cell<bool>,
    dock_back: bool,
) {
    let _ = pl.hide();
    floating_visible.set(false);

    let main_ps = ui.global::<PlaylistState>();
    let pl_ps = pl.global::<PlaylistState>();
    main_ps.set_is_visible(false);
    pl_ps.set_is_visible(false);

    if dock_back {
        main_ps.set_is_detached(false);
        pl_ps.set_is_detached(false);
        main_ps.set_inline_hidden(false);
        pl_ps.set_inline_hidden(false);
    }
}

fn open_docked_playlist_drawer(ui: &MainWindow) {
    ui.set_room_card_open(false);
    if ui.get_right_drawer_mode() == 2 && !ui.global::<ControlState>().get_is_detached() {
        ui.set_control_panel_open(false);
    }
    ui.set_right_drawer_mode(1);
    ui.set_right_drawer_open(true);
}

fn play_playlist_index(ui: &MainWindow, st: &AppState, idx: i32) {
    if idx < 0 {
        return;
    }
    let pos = idx as usize;
    let is_cue = st.active_cue.borrow().is_some();
    if is_cue {
        let jumped = st
            .active_cue
            .borrow_mut()
            .as_mut()
            .and_then(|cue| cue.jump_to(pos))
            .is_some();
        if jumped {
            play_active_cue_track(ui, st);
        }
        return;
    }
    let (_, queue, _) = st.library_store.snapshot();
    if let Some(entry) = queue.get(pos) {
        let p = PathBuf::from(&entry.path);
        if p.exists() {
            open_media_path_keep_playlist(&p, ui, st);
        } else {
            ui.set_status_text(
                if is_en(st) {
                    "File not found on disk"
                } else {
                    "Файл не найден на диске"
                }
                .into(),
            );
        }
    }
}

fn remove_folder_with_status(ui: &MainWindow, st: &AppState, folder_key: &str) {
    if folder_key.is_empty() {
        return;
    }
    let en = is_en(st);
    let (_, queue, _) = st.library_store.snapshot();
    let folder_name = queue
        .iter()
        .map(|e| folder_group_info(&e.path))
        .find(|(k, _)| k == folder_key)
        .map(|(_, n)| n)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| folder_key.to_string());

    let removed = st.library_store.remove_folder_from_active(folder_key);
    if removed == 0 {
        return;
    }
    if st.library_store.is_active_playlist_temp() && st.library_store.snapshot().1.is_empty() {
        st.playlist_title.borrow_mut().clear();
    }
    sync_library_ui(ui, st);
    let msg = if en {
        format!("Removed folder \"{folder_name}\" ({removed})")
    } else {
        format!("Убрана папка «{folder_name}» ({removed})")
    };
    ui.set_status_text(msg.into());
}

fn show_playlist_tab_context_menu(
    ui: &MainWindow,
    pl: &PlaylistWindow,
    st: &AppState,
    tab_id: &str,
    is_floating: bool,
) {
    let en = is_en(st);
    let temp_label = temp_playlist_label(en);
    let summaries = st.library_store.playlist_summaries(temp_label);
    let Some(tab) = summaries.iter().find(|s| s.id == tab_id) else {
        return;
    };
    let anchor_title = if is_floating {
        Some(PLAYLIST_WIN_TITLE)
    } else {
        None
    };

    if tab.is_temp {
        let items = vec![
            PopupMenuItem::Action {
                id: 2,
                label: if en {
                    "Save Current as Playlist..."
                } else {
                    "Сохранить как плейлист..."
                }
                .into(),
                checked: false,
                enabled: tab.count > 0,
            },
            PopupMenuItem::Action {
                id: 1,
                label: if en {
                    "New Playlist..."
                } else {
                    "Новый плейлист..."
                }
                .into(),
                checked: false,
                enabled: true,
            },
            PopupMenuItem::Separator,
            PopupMenuItem::Action {
                id: 3,
                label: if en {
                    "Clear Current"
                } else {
                    "Очистить текущий"
                }
                .into(),
                checked: false,
                enabled: tab.count > 0,
            },
        ];
        if let Some(cmd) = win_drop::show_popup_menu_for_title(anchor_title, &items) {
            match cmd {
                1 => open_playlist_editor(ui, pl, 1, "", ""),
                2 => {
                    let suggested = st.library_store.temp_playlist_title();
                    open_playlist_editor(ui, pl, 2, "", &suggested);
                }
                3 if st.library_store.switch_playlist("") => {
                    st.playlist_title.borrow_mut().clear();
                    st.library_store.clear_queue();
                    sync_library_ui(ui, st);
                    ui.set_status_text(
                        if en {
                            "Playlist cleared"
                        } else {
                            "Плейлист очищен"
                        }
                        .into(),
                    );
                }
                _ => {}
            }
        }
        return;
    }

    let items = vec![
        PopupMenuItem::Action {
            id: 10,
            label: if en { "Open" } else { "Открыть" }.into(),
            checked: tab.active,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 11,
            label: if en {
                "Rename..."
            } else {
                "Переименовать..."
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 12,
            label: if en {
                "New Playlist..."
            } else {
                "Новый плейлист..."
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 13,
            label: if en {
                "Clear Tracks"
            } else {
                "Очистить треки"
            }
            .into(),
            checked: false,
            enabled: tab.active && tab.count > 0,
        },
        PopupMenuItem::Action {
            id: 14,
            label: if en {
                "Delete Playlist"
            } else {
                "Удалить плейлист"
            }
            .into(),
            checked: false,
            enabled: true,
        },
    ];
    if let Some(cmd) = win_drop::show_popup_menu_for_title(anchor_title, &items) {
        match cmd {
            10 => {
                if st.library_store.switch_playlist(tab_id) {
                    reset_playlist_editor(&ui.as_weak(), &pl.as_weak());
                    sync_library_ui(ui, st);
                }
            }
            11 => open_playlist_editor(ui, pl, 3, tab_id, &tab.name),
            12 => open_playlist_editor(ui, pl, 1, "", ""),
            13 => {
                if tab.active {
                    st.library_store.clear_queue();
                    sync_library_ui(ui, st);
                    ui.set_status_text(
                        if en {
                            "Playlist cleared"
                        } else {
                            "Плейлист очищен"
                        }
                        .into(),
                    );
                }
            }
            14 => {
                let name = tab.name.clone();
                if st.library_store.delete_playlist(tab_id) {
                    reset_playlist_editor(&ui.as_weak(), &pl.as_weak());
                    sync_library_ui(ui, st);
                    let msg = if en {
                        format!("Deleted playlist \"{name}\"")
                    } else {
                        format!("Удалён плейлист «{name}»")
                    };
                    ui.set_status_text(msg.into());
                }
            }
            _ => {}
        }
    }
}

fn show_playlist_group_context_menu(
    ui: &MainWindow,
    st: &AppState,
    group_key: &str,
    is_floating: bool,
) {
    if group_key.trim().is_empty() {
        return;
    }
    let en = is_en(st);
    let collapsed = st.library_store.is_group_collapsed(group_key);
    let (_, queue, _) = st.library_store.snapshot();
    let sample_file = queue
        .iter()
        .find(|e| folder_group_info(&e.path).0 == group_key)
        .map(|e| e.path.as_str());
    let disk_dir = resolve_folder_disk_path(group_key, sample_file);
    let anchor_title = if is_floating {
        Some(PLAYLIST_WIN_TITLE)
    } else {
        None
    };

    let items = vec![
        PopupMenuItem::Action {
            id: 1,
            label: if collapsed {
                if en {
                    "Expand Folder"
                } else {
                    "Развернуть папку"
                }
            } else if en {
                "Collapse Folder"
            } else {
                "Свернуть папку"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 2,
            label: if en {
                "Collapse All"
            } else {
                "Свернуть все"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 3,
            label: if en {
                "Expand All"
            } else {
                "Развернуть все"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 4,
            label: if en {
                "Open in Explorer"
            } else {
                "Открыть в Проводнике"
            }
            .into(),
            checked: false,
            enabled: disk_dir.is_some(),
        },
        PopupMenuItem::Action {
            id: 5,
            label: if en {
                "Remove Folder from Playlist"
            } else {
                "Убрать папку из плейлиста"
            }
            .into(),
            checked: false,
            enabled: true,
        },
    ];

    if let Some(cmd) = win_drop::show_popup_menu_for_title(anchor_title, &items) {
        match cmd {
            1 => {
                st.library_store.toggle_group_collapsed(group_key);
                sync_playlist_ui(ui, st);
            }
            2 => {
                st.library_store.set_all_groups_collapsed(true);
                sync_playlist_ui(ui, st);
            }
            3 => {
                st.library_store.set_all_groups_collapsed(false);
                sync_playlist_ui(ui, st);
            }
            4 => {
                if let Some(dir) = disk_dir.as_deref() {
                    let _ = win_drop::reveal_in_explorer(dir);
                }
            }
            5 => remove_folder_with_status(ui, st, group_key),
            _ => {}
        }
    }
}

fn show_playlist_context_menu(
    ui: &MainWindow,
    pl: &PlaylistWindow,
    st: &AppState,
    floating_visible: &Cell<bool>,
    drop_tx: &Sender<Vec<PathBuf>>,
    idx: i32,
    is_floating: bool,
) {
    let en = is_en(st);
    let is_cue = st.active_cue.borrow().is_some();
    let (_, queue, _) = st.library_store.snapshot();
    let anchor_title = if is_floating {
        Some(PLAYLIST_WIN_TITLE)
    } else {
        None
    };

    if idx >= 0 {
        let pos = idx as usize;
        let target_path: Option<PathBuf> = if is_cue {
            st.active_cue
                .borrow()
                .as_ref()
                .and_then(|cue| cue.sheet.tracks.get(pos))
                .map(|t| t.file_path.clone())
        } else {
            queue.get(pos).map(|e| PathBuf::from(&e.path))
        };
        let Some(path) = target_path else { return };
        let group_key = if is_cue {
            String::new()
        } else {
            folder_group_info(&path.to_string_lossy()).0
        };
        let group_has_multiple = !group_key.is_empty()
            && queue
                .iter()
                .filter(|e| folder_group_info(&e.path).0 == group_key)
                .count()
                > 1;

        let mut items = vec![PopupMenuItem::Action {
            id: 1,
            label: if en {
                "Play"
            } else {
                "Воспроизвести"
            }
            .into(),
            checked: false,
            enabled: true,
        }];
        if !is_cue {
            items.push(PopupMenuItem::Action {
                id: 2,
                label: if en {
                    "Remove from Playlist"
                } else {
                    "Убрать из Плейлиста"
                }
                .into(),
                checked: false,
                enabled: true,
            });
            if group_has_multiple {
                items.push(PopupMenuItem::Action {
                    id: 8,
                    label: if en {
                        "Remove Folder from Playlist"
                    } else {
                        "Убрать папку из Плейлиста"
                    }
                    .into(),
                    checked: false,
                    enabled: true,
                });
            }
        }
        items.push(PopupMenuItem::Action {
            id: 3,
            label: if en {
                "Show in Explorer"
            } else {
                "Показать в Проводнике"
            }
            .into(),
            checked: false,
            enabled: true,
        });
        if !is_cue {
            items.push(PopupMenuItem::Separator);
            items.push(PopupMenuItem::Action {
                id: 4,
                label: if en {
                    "Add Files..."
                } else {
                    "Добавить файлы..."
                }
                .into(),
                checked: false,
                enabled: true,
            });
            items.push(PopupMenuItem::Action {
                id: 5,
                label: if en {
                    "Open Folder..."
                } else {
                    "Открыть папку..."
                }
                .into(),
                checked: false,
                enabled: true,
            });
            items.push(PopupMenuItem::Action {
                id: 6,
                label: if en {
                    "Clear Playlist"
                } else {
                    "Очистить Плейлист"
                }
                .into(),
                checked: false,
                enabled: !queue.is_empty(),
            });
        }

        let target_key = path_key(&path.to_string_lossy());
        if let Some(cmd) = win_drop::show_popup_menu_for_title(anchor_title, &items) {
            match cmd {
                1 => {
                    if is_cue {
                        if st
                            .active_cue
                            .borrow()
                            .as_ref()
                            .is_some_and(|c| pos < c.sheet.tracks.len())
                        {
                            play_playlist_index(ui, st, idx);
                        }
                    } else {
                        let (_, cur_q, _) = st.library_store.snapshot();
                        if let Some(cur_pos) =
                            cur_q.iter().position(|e| path_key(&e.path) == target_key)
                        {
                            play_playlist_index(ui, st, cur_pos as i32);
                        }
                    }
                }
                2 => {
                    let (_, cur_q, _) = st.library_store.snapshot();
                    if let Some(cur_pos) =
                        cur_q.iter().position(|e| path_key(&e.path) == target_key)
                    {
                        st.library_store.remove_from_queue(cur_pos);
                        if st.library_store.is_active_playlist_temp()
                            && st.library_store.snapshot().1.is_empty()
                        {
                            st.playlist_title.borrow_mut().clear();
                        }
                        sync_library_ui(ui, st);
                    }
                }
                8 => remove_folder_with_status(ui, st, &group_key),
                3 => {
                    let _ = win_drop::reveal_in_explorer(&path);
                }
                4 => ui.invoke_add_to_queue(),
                5 => ui.invoke_open_folder(),
                6 => {
                    if st.library_store.is_active_playlist_temp() {
                        st.playlist_title.borrow_mut().clear();
                    }
                    st.library_store.clear_queue();
                    sync_library_ui(ui, st);
                    ui.set_status_text(
                        if en {
                            "Playlist cleared"
                        } else {
                            "Плейлист очищен"
                        }
                        .into(),
                    );
                }
                _ => {}
            }
        }
        return;
    }

    // Меню по пустому месту / шапке Плейлиста
    let has_media = ui.get_has_video();
    let detached = ui.global::<PlaylistState>().get_is_detached();
    let is_temp = st.library_store.is_active_playlist_temp();
    let mut items = vec![
        PopupMenuItem::Action {
            id: 10,
            label: if ui.get_is_playing() {
                if en {
                    "Pause"
                } else {
                    "Пауза"
                }
            } else if en {
                "Play"
            } else {
                "Воспроизвести"
            }
            .into(),
            checked: false,
            enabled: has_media,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 4,
            label: if en {
                "Add Files..."
            } else {
                "Добавить файлы..."
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 5,
            label: if en {
                "Open Folder..."
            } else {
                "Открыть папку..."
            }
            .into(),
            checked: false,
            enabled: true,
        },
    ];
    if !is_cue && is_temp && !queue.is_empty() {
        items.push(PopupMenuItem::Action {
            id: 9,
            label: if en {
                "Save Current as Playlist..."
            } else {
                "Сохранить как плейлист..."
            }
            .into(),
            checked: false,
            enabled: true,
        });
    }
    items.push(PopupMenuItem::Action {
        id: 7,
        label: if detached {
            if en {
                "Dock to Panel"
            } else {
                "Вернуть в панель"
            }
        } else if en {
            "Detach Window"
        } else {
            "Открепить окно"
        }
        .into(),
        checked: detached,
        enabled: true,
    });
    items.push(PopupMenuItem::Separator);
    items.push(PopupMenuItem::Action {
        id: 6,
        label: if en {
            "Clear Playlist"
        } else {
            "Очистить Плейлист"
        }
        .into(),
        checked: false,
        enabled: !is_cue && !queue.is_empty(),
    });

    if let Some(cmd) = win_drop::show_popup_menu_for_title(anchor_title, &items) {
        match cmd {
            10 => ui.invoke_toggle_play(),
            4 => ui.invoke_add_to_queue(),
            5 => ui.invoke_open_folder(),
            9 => {
                let suggested = st.library_store.temp_playlist_title();
                open_playlist_editor(ui, pl, 2, "", &suggested);
            }
            6 => {
                if st.library_store.is_active_playlist_temp() {
                    st.playlist_title.borrow_mut().clear();
                }
                st.library_store.clear_queue();
                sync_library_ui(ui, st);
                ui.set_status_text(
                    if en {
                        "Playlist cleared"
                    } else {
                        "Плейлист очищен"
                    }
                    .into(),
                );
            }
            7 => {
                if detached {
                    if floating_visible.get() {
                        capture_playlist_window_layout(pl, st);
                    }
                    st.ui_layout.borrow_mut().playlist_window.detached = false;
                    hide_floating_playlist(ui, pl, floating_visible, true);
                    if !(ui.get_active_nav() == 0 && ui.get_has_video() && ui.get_is_audio_mode()) {
                        open_docked_playlist_drawer(ui);
                    }
                    persist_app_config_now(st);
                } else {
                    if ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 1 {
                        ui.set_right_drawer_open(false);
                    }
                    st.ui_layout.borrow_mut().playlist_window.detached = true;
                    show_floating_playlist(ui, pl, floating_visible, st, drop_tx);
                    persist_app_config_now(st);
                }
            }
            _ => {}
        }
    }
}

fn resolve_folder_disk_path(folder_key: &str, sample_file: Option<&str>) -> Option<PathBuf> {
    if !folder_key.is_empty() {
        let direct = PathBuf::from(folder_key);
        if direct.is_dir() {
            return Some(direct);
        }
    }
    if let Some(file) = sample_file {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            if path_key(&dir.to_string_lossy()) == folder_key && dir.is_dir() {
                return Some(dir.to_path_buf());
            }
            cur = dir.parent();
        }
        if let Some(parent) = Path::new(file).parent().filter(|p| p.is_dir()) {
            return Some(parent.to_path_buf());
        }
    }
    None
}

fn show_library_item_context_menu(ui: &MainWindow, st: &AppState, raw_path: &str) {
    if raw_path.trim().is_empty() {
        return;
    }
    let en = is_en(st);
    let path = PathBuf::from(raw_path);
    let items = vec![
        PopupMenuItem::Action {
            id: 1,
            label: if en {
                "Play"
            } else {
                "Воспроизвести"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 2,
            label: if en {
                "Play Next"
            } else {
                "Играть следующим"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Action {
            id: 3,
            label: if en {
                "Add to Playlist"
            } else {
                "Добавить в Плейлист"
            }
            .into(),
            checked: false,
            enabled: true,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 4,
            label: if en {
                "Show in Explorer"
            } else {
                "Показать в Проводнике"
            }
            .into(),
            checked: false,
            enabled: true,
        },
    ];

    if let Some(cmd) = win_drop::show_popup_menu(&items) {
        match cmd {
            1 => {
                if path.exists() {
                    open_media_path(&path, ui, st);
                } else {
                    ui.set_status_text(
                        if en {
                            "File not found on disk"
                        } else {
                            "Файл не найден на диске"
                        }
                        .into(),
                    );
                }
            }
            2 => {
                let cur = st.current_path.borrow().clone();
                st.library_store.insert_play_next(&cur, &path);
                sync_library_ui(ui, st);
                let name = file_name_str(&path);
                let msg = if en {
                    format!("Playing next: {name}")
                } else {
                    format!("Следующий в плейлисте: {name}")
                };
                ui.set_status_text(msg.into());
            }
            3 => {
                st.library_store.add_to_queue(std::slice::from_ref(&path));
                sync_library_ui(ui, st);
                let name = file_name_str(&path);
                let msg = if en {
                    format!("Added to playlist: {name}")
                } else {
                    format!("Добавлено в плейлист: {name}")
                };
                ui.set_status_text(msg.into());
            }
            4 => {
                let _ = win_drop::reveal_in_explorer(&path);
            }
            _ => {}
        }
    }
}

fn show_library_folder_context_menu(ui: &MainWindow, st: &AppState, filter: i32, folder_key: &str) {
    if folder_key.trim().is_empty() {
        return;
    }
    let en = is_en(st);
    let only_audio = match filter {
        3 => Some(false),
        4 => Some(true),
        _ => None,
    };
    let cancel = SearchCancel::new();
    let indexed = st.library_store.indexer().query_all_filtered_in_folder(
        "",
        only_audio,
        Some(folder_key),
        &cancel,
    );

    let mut files: Vec<PathBuf> = indexed.iter().map(|f| PathBuf::from(&f.path)).collect();
    files.sort_by(|a, b| {
        let pa = a.to_string_lossy();
        let pb = b.to_string_lossy();
        natural_cmp(&pa, &pb)
    });

    let disk_dir = resolve_folder_disk_path(folder_key, indexed.first().map(|f| f.path.as_str()));
    if files.is_empty() {
        if let Some(dir) = disk_dir.as_ref() {
            files = collect_media_from_paths(std::slice::from_ref(dir));
        }
    }
    let has_files = !files.is_empty();
    let has_dir = disk_dir.is_some();

    let items = vec![
        PopupMenuItem::Action {
            id: 1,
            label: if en {
                "Play Folder"
            } else {
                "Играть папку"
            }
            .into(),
            checked: false,
            enabled: has_files,
        },
        PopupMenuItem::Action {
            id: 2,
            label: if en {
                "Add Folder to Playlist"
            } else {
                "Добавить папку в Плейлист"
            }
            .into(),
            checked: false,
            enabled: has_files,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 3,
            label: if en {
                "Open in Explorer"
            } else {
                "Открыть в Проводнике"
            }
            .into(),
            checked: false,
            enabled: has_dir,
        },
    ];

    if let Some(cmd) = win_drop::show_popup_menu(&items) {
        let folder_name = disk_dir
            .as_deref()
            .map(file_name_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                Path::new(folder_key)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| folder_key.to_string())
            });
        match cmd {
            1 if has_files => {
                *st.playlist_title.borrow_mut() = folder_name.clone();
                st.library_store.replace_temp_playlist(&files, &folder_name);
                ui.global::<PlaylistState>().set_inline_hidden(false);
                open_media_path_keep_playlist(&files[0], ui, st);
                ui.set_active_nav(0);
                let msg = if en {
                    format!("Folder \"{folder_name}\": {} items", files.len())
                } else {
                    format!("Папка «{folder_name}»: {} в плейлисте", files.len())
                };
                ui.set_status_text(msg.into());
            }
            2 if has_files => {
                if st.library_store.is_active_playlist_temp()
                    && st.library_store.temp_playlist_title().is_empty()
                {
                    st.library_store.set_temp_playlist_title(&folder_name);
                    *st.playlist_title.borrow_mut() = folder_name.clone();
                }
                st.library_store.add_to_queue(&files);
                sync_library_ui(ui, st);
                let msg = if en {
                    format!("Added {} items from \"{folder_name}\"", files.len())
                } else {
                    format!("Добавлено {} из «{folder_name}»", files.len())
                };
                ui.set_status_text(msg.into());
            }
            3 => {
                if let Some(dir) = disk_dir.as_deref() {
                    let _ = win_drop::reveal_in_explorer(dir);
                }
            }
            _ => {}
        }
    }
}

fn bind_playlist_state_callbacks(
    ps: PlaylistState<'_>,
    ui_weak: Weak<MainWindow>,
    pl_weak: Weak<PlaylistWindow>,
    st: AppState,
    floating_visible: Rc<Cell<bool>>,
    drop_tx: Sender<Vec<PathBuf>>,
) {
    // ЛКМ по треку — выбрать и сразу запустить без затирания плейлиста
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_play_index(move |idx| {
            if let Some(ui) = ui_weak.upgrade() {
                play_playlist_index(&ui, &st, idx);
            }
        });
    }

    // Удаление трека из плейлиста
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_remove_index(move |idx| {
            if idx < 0 || st.active_cue.borrow().is_some() {
                return;
            }
            st.library_store.remove_from_queue(idx as usize);
            if st.library_store.is_active_playlist_temp()
                && st.library_store.snapshot().1.is_empty()
            {
                st.playlist_title.borrow_mut().clear();
            }
            if let Some(ui) = ui_weak.upgrade() {
                sync_library_ui(&ui, &st);
            }
        });
    }

    // Переключение глазика seen/unseen на видео-строке плейлиста
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_toggle_watched(move |idx| {
            if idx < 0 || st.active_cue.borrow().is_some() {
                return;
            }
            let (_, queue, _) = st.library_store.snapshot();
            let Some(entry) = queue.get(idx as usize) else {
                return;
            };
            if has_ext(Path::new(&entry.path), AUDIO_EXTS) {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                super::plugins::toggle_playlist_watched(&ui, &st, &entry.path);
            }
        });
    }

    // ПКМ по треку или свободному полю Плейлиста — нативное Win32-меню
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        let vis = floating_visible.clone();
        let tx = drop_tx.clone();
        ps.on_context_menu(move |idx, is_floating| {
            let ui_weak = ui_weak.clone();
            let pl_weak = pl_weak.clone();
            let st = st.clone();
            let vis = vis.clone();
            let tx = tx.clone();
            crate::defer_ui(move || {
                if let (Some(ui), Some(pl)) = (ui_weak.upgrade(), pl_weak.upgrade()) {
                    show_playlist_context_menu(&ui, &pl, &st, &vis, &tx, idx, is_floating);
                }
            });
        });
    }

    // Переключение вкладки плейлиста («Текущий» <-> сохранённый)
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        ps.on_select_playlist(move |id| {
            if st.library_store.switch_playlist(id.as_str()) {
                reset_playlist_editor(&ui_weak, &pl_weak);
                if let Some(ui) = ui_weak.upgrade() {
                    sync_library_ui(&ui, &st);
                }
            }
        });
    }

    // ПКМ по вкладке плейлиста
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        ps.on_tab_context_menu(move |tab_id, is_floating| {
            let ui_weak = ui_weak.clone();
            let pl_weak = pl_weak.clone();
            let st = st.clone();
            let tab_id = tab_id.to_string();
            crate::defer_ui(move || {
                if let (Some(ui), Some(pl)) = (ui_weak.upgrade(), pl_weak.upgrade()) {
                    show_playlist_tab_context_menu(&ui, &pl, &st, &tab_id, is_floating);
                }
            });
        });
    }

    // Сохранение inline-редактора плейлистов (1=создать, 2=сохранить текущий как, 3=переименовать)
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        ps.on_submit_playlist_editor(move |mode, target_id, raw_name| {
            reset_playlist_editor(&ui_weak, &pl_weak);
            let name = raw_name.trim();
            if name.is_empty() {
                return;
            }
            let en = is_en(&st);
            let Some(ui) = ui_weak.upgrade() else { return };
            match mode {
                1 => {
                    if st.library_store.create_playlist(name, false).is_some() {
                        sync_library_ui(&ui, &st);
                        let msg = if en {
                            format!("Created playlist \"{name}\"")
                        } else {
                            format!("Создан плейлист «{name}»")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                2 => {
                    if st.library_store.create_playlist(name, true).is_some() {
                        sync_library_ui(&ui, &st);
                        let msg = if en {
                            format!("Saved playlist \"{name}\"")
                        } else {
                            format!("Сохранён плейлист «{name}»")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                3 if st.library_store.rename_playlist(target_id.as_str(), name) => {
                    sync_library_ui(&ui, &st);
                    let msg = if en {
                        format!("Renamed playlist to \"{name}\"")
                    } else {
                        format!("Плейлист переименован: «{name}»")
                    };
                    ui.set_status_text(msg.into());
                }
                _ => {}
            }
        });
    }

    // Сворачивание / разворачивание группы папки
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_toggle_group(move |group_key| {
            st.library_store.toggle_group_collapsed(group_key.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                sync_playlist_ui(&ui, &st);
            }
        });
    }

    // Удаление целой папки из плейлиста по кнопке ×
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_remove_group(move |group_key| {
            if let Some(ui) = ui_weak.upgrade() {
                remove_folder_with_status(&ui, &st, group_key.as_str());
            }
        });
    }

    // ПКМ по шапке группы папки
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_group_context_menu(move |group_key, is_floating| {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            let group_key = group_key.to_string();
            crate::defer_ui(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    show_playlist_group_context_menu(&ui, &st, &group_key, is_floating);
                }
            });
        });
    }

    // Пауза/плей
    {
        let ui_weak = ui_weak.clone();
        ps.on_toggle_play(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_toggle_play();
            }
        });
    }

    // Предыдущий трек
    {
        let ui_weak = ui_weak.clone();
        ps.on_prev_track(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_play_prev_in_queue();
            }
        });
    }

    // Следующий трек
    {
        let ui_weak = ui_weak.clone();
        ps.on_next_track(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_play_next_in_queue();
            }
        });
    }

    // Громкость из плавающего окна плейлиста
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        ps.on_set_volume(move |vol| {
            if !vol.is_finite() {
                return;
            }
            let raw_max = st.volume_max.get();
            let vmax = if raw_max.is_finite() {
                raw_max.clamp(50.0, 130.0)
            } else {
                100.0
            };
            let clamped = vol.clamp(0.0, vmax);
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_set_volume(clamped);
            }
            for_both_ps(&ui_weak, &pl_weak, |ps| ps.set_volume(clamped));
        });
    }

    // Мьют из плавающего окна плейлиста
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        ps.on_toggle_mute(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_toggle_mute();
                let muted = ui.get_is_muted();
                for_both_ps(&ui_weak, &pl_weak, |ps| ps.set_is_muted(muted));
            }
        });
    }

    // Загрузить папку плейлистом
    {
        let ui_weak = ui_weak.clone();
        ps.on_open_folder(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_open_folder();
            }
        });
    }

    // Добавить файлы
    {
        let ui_weak = ui_weak.clone();
        ps.on_add_files(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_add_to_queue();
            }
        });
    }

    // Очистить плейлист
    {
        let ui_weak = ui_weak.clone();
        let st = st.clone();
        ps.on_clear_playlist(move || {
            if st.library_store.is_active_playlist_temp() {
                st.playlist_title.borrow_mut().clear();
            }
            st.library_store.clear_queue();
            if let Some(ui) = ui_weak.upgrade() {
                sync_library_ui(&ui, &st);
                ui.set_status_text(
                    if is_en(&st) {
                        "Playlist cleared"
                    } else {
                        "Плейлист очищен"
                    }
                    .into(),
                );
            }
        });
    }

    // Открепить <-> Вернуть обратно в панель / AudioStage
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        let vis = floating_visible.clone();
        let tx = drop_tx.clone();
        ps.on_toggle_detach(move || {
            let (Some(ui), Some(pl)) = (ui_weak.upgrade(), pl_weak.upgrade()) else {
                return;
            };
            if ui.global::<PlaylistState>().get_is_detached() {
                if vis.get() {
                    capture_playlist_window_layout(&pl, &st);
                }
                st.ui_layout.borrow_mut().playlist_window.detached = false;
                hide_floating_playlist(&ui, &pl, &vis, true);
                if !(ui.get_active_nav() == 0 && ui.get_has_video() && ui.get_is_audio_mode()) {
                    open_docked_playlist_drawer(&ui);
                }
                persist_app_config_now(&st);
            } else {
                if ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 1 {
                    ui.set_right_drawer_open(false);
                }
                st.ui_layout.borrow_mut().playlist_window.detached = true;
                show_floating_playlist(&ui, &pl, &vis, &st, &tx);
                persist_app_config_now(&st);
            }
        });
    }

    // Поверх всех окон / поверх игр
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        ps.on_toggle_pinned(move || {
            let next = ui_weak
                .upgrade()
                .map(|u| !u.global::<PlaylistState>().get_is_pinned())
                .unwrap_or(true);
            st.ui_layout.borrow_mut().playlist_window.pinned = next;
            for_both_ps(&ui_weak, &pl_weak, |ps| ps.set_is_pinned(next));
            let _ = win_drop::set_window_topmost_by_title(PLAYLIST_WIN_TITLE, next);
            persist_app_config_now(&st);
        });
    }

    // Прозрачность плавающего окна
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        ps.on_set_opacity(move |pct| {
            if !pct.is_finite() {
                return;
            }
            let clamped = pct.clamp(25.0, 100.0);
            st.ui_layout.borrow_mut().playlist_window.opacity_pct = clamped;
            for_both_ps(&ui_weak, &pl_weak, |ps| ps.set_opacity_pct(clamped));
            let alpha = ((clamped / 100.0) * 255.0).round() as u8;
            if !win_drop::set_window_opacity_by_title(PLAYLIST_WIN_TITLE, alpha) {
                Timer::single_shot(Duration::from_millis(90), move || {
                    let _ = win_drop::set_window_opacity_by_title(PLAYLIST_WIN_TITLE, alpha);
                });
            }
        });
    }

    // Закрыть (в плавающем режиме прячет окно и автоматически прикрепляет обратно в UI; в AudioStage сворачивает карточку)
    {
        let ui_weak = ui_weak.clone();
        let pl_weak = pl_weak.clone();
        let st = st.clone();
        let vis = floating_visible.clone();
        ps.on_close_panel(move || {
            let (Some(ui), Some(pl)) = (ui_weak.upgrade(), pl_weak.upgrade()) else {
                return;
            };
            if vis.get() || ui.global::<PlaylistState>().get_is_detached() {
                if vis.get() {
                    capture_playlist_window_layout(&pl, &st);
                }
                st.ui_layout.borrow_mut().playlist_window.detached = false;
                hide_floating_playlist(&ui, &pl, &vis, true);
                persist_app_config_now(&st);
            } else {
                ui.global::<PlaylistState>().set_inline_hidden(true);
                pl.global::<PlaylistState>().set_inline_hidden(true);
            }
        });
    }
}

pub(crate) fn bind_playlist_window(
    ui: &MainWindow,
    pl: &PlaylistWindow,
    st: &AppState,
    drop_tx: Sender<Vec<PathBuf>>,
) {
    *st.playlist_win.borrow_mut() = Some(pl.as_weak());
    let init_pl_layout = st.ui_layout.borrow().playlist_window.clone();
    let floating_visible = Rc::new(Cell::new(false));
    let tabs_model = ModelRc::from(Rc::new(VecModel::<PlaylistTabItem>::default()));

    sync_playlist_window_theme(ui, pl);

    for ps in [ui.global::<PlaylistState>(), pl.global::<PlaylistState>()] {
        ps.set_is_detached(init_pl_layout.detached);
        ps.set_is_pinned(init_pl_layout.pinned);
        ps.set_opacity_pct(init_pl_layout.normalized_opacity());
        ps.set_tabs(tabs_model.clone());
        ps.set_items(ModelRc::from(st.playlist_model.clone()));
        bind_playlist_state_callbacks(
            ps,
            ui.as_weak(),
            pl.as_weak(),
            st.clone(),
            floating_visible.clone(),
            drop_tx.clone(),
        );
    }

    // Нативное перетаскивание плавающего окна плейлиста
    pl.on_start_window_drag(move || {
        let _ = win_drop::begin_window_drag_by_title(PLAYLIST_WIN_TITLE);
    });

    // Системное закрытие (Alt+F4 / крестик на панели задач) ведём через тот же close_panel
    {
        let pl_weak = pl.as_weak();
        pl.window().on_close_requested(move || {
            if let Some(pl) = pl_weak.upgrade() {
                pl.global::<PlaylistState>().invoke_close_panel();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    // Единая кнопка Плейлиста в PlayerBar:
    // прикреплён -> открыть/закрыть правую шторку; откреплён -> показать/скрыть плавающее окно.
    {
        let ui_weak = ui.as_weak();
        let pl_weak = pl.as_weak();
        let st = st.clone();
        let vis = floating_visible.clone();
        let tx = drop_tx.clone();
        ui.on_toggle_playlist_panel(move || {
            let (Some(ui), Some(pl)) = (ui_weak.upgrade(), pl_weak.upgrade()) else {
                return;
            };
            if ui.global::<PlaylistState>().get_is_detached() {
                if vis.get() {
                    capture_playlist_window_layout(&pl, &st);
                    hide_floating_playlist(&ui, &pl, &vis, false);
                    persist_app_config_now(&st);
                } else {
                    show_floating_playlist(&ui, &pl, &vis, &st, &tx);
                }
            } else if ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 1 {
                ui.set_right_drawer_open(false);
            } else {
                open_docked_playlist_drawer(&ui);
            }
        });
    }

    // Кнопка «Показать окно» из карточки откреплённого плейлиста в RightPanel
    {
        let ui_weak = ui.as_weak();
        let pl_weak = pl.as_weak();
        let st = st.clone();
        let vis = floating_visible.clone();
        let tx = drop_tx;
        ui.on_open_floating_playlist(move || {
            let (Some(ui), Some(pl)) = (ui_weak.upgrade(), pl_weak.upgrade()) else {
                return;
            };
            show_floating_playlist(&ui, &pl, &vis, &st, &tx);
        });
    }

    // ПКМ по карточке / строке Библиотеки и Истории
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_item_context_menu(move |path| {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            let path = path.to_string();
            crate::defer_ui(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    show_library_item_context_menu(&ui, &st, &path);
                }
            });
        });
    }

    // ПКМ по папке в дереве Библиотеки
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_folder_context_menu(move |filter, folder_key| {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            let folder_key = folder_key.to_string();
            crate::defer_ui(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    show_library_folder_context_menu(&ui, &st, filter, &folder_key);
                }
            });
        });
    }

    sync_playlist_ui(ui, st);
}

fn resolve_queue_step_index(
    paths: &[String],
    current_path: &str,
    delta: isize,
    wrap: bool,
) -> Option<usize> {
    let len = paths.len();
    if len == 0 {
        return None;
    }
    if current_path.is_empty() {
        return if delta >= 0 { Some(0) } else { Some(len - 1) };
    }
    let cur_key = path_key(current_path);
    let pos = paths.iter().position(|p| path_key(p) == cur_key)?;
    if delta >= 0 {
        if pos + 1 < len {
            Some(pos + 1)
        } else if wrap && len > 1 {
            Some(0)
        } else {
            None
        }
    } else if pos > 0 {
        Some(pos - 1)
    } else if wrap && len > 1 {
        Some(len - 1)
    } else {
        None
    }
}

fn pick_step_target(
    paths: &[String],
    current_path: &str,
    delta: isize,
    wrap: bool,
    shuffle: bool,
) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let idx = if delta >= 0 && shuffle && paths.len() > 1 {
        let cur_key = path_key(current_path);
        if current_path.is_empty() || paths.iter().any(|p| path_key(p) == cur_key) {
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(1);
            let mut idx = seed % paths.len();
            if !current_path.is_empty() && path_key(&paths[idx]) == cur_key {
                idx = (idx + 1) % paths.len();
            }
            Some(idx)
        } else {
            None
        }
    } else {
        resolve_queue_step_index(paths, current_path, delta, wrap)
    }?;
    paths.get(idx).cloned()
}

/// Собирает соседние медиафайлы того же типа (видео к видео, аудио к аудио) в папке текущего файла.
fn collect_sibling_media_paths(current_path: &str) -> Vec<String> {
    if current_path.is_empty() {
        return Vec::new();
    }
    let cur = Path::new(current_path);
    let Some(dir) = cur.parent() else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let want_audio = has_ext(cur, AUDIO_EXTS);
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if mod_audio::is_cue_path(&path) || !is_playable_media_file(&path) {
            continue;
        }
        if has_ext(&path, AUDIO_EXTS) == want_audio {
            if want_audio && is_empty_htoa_audio(&path) {
                continue;
            }
            files.push(path);
        }
    }
    files.sort_by(|a, b| natural_cmp(&file_name_str(a), &file_name_str(b)));
    files
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn collect_library_view_paths(st: &AppState, current_path: &str) -> Vec<String> {
    let want_audio = if current_path.is_empty() {
        None
    } else {
        Some(has_ext(Path::new(current_path), AUDIO_EXTS))
    };
    st.library_virtual.borrow().collect_paths(want_audio)
}

fn step_playlist_dir(ui: &MainWindow, st: &AppState, delta: isize, wrap: bool) -> bool {
    // 1. Активный .cue лист
    if st.active_cue.borrow().is_some() {
        let cue_stepped = {
            let mut guard = st.active_cue.borrow_mut();
            if let Some(cue) = guard.as_mut() {
                if cue.step(if delta >= 0 { 1 } else { -1 }).is_some() {
                    true
                } else if wrap && cue.sheet.tracks.len() > 1 {
                    let edge = if delta >= 0 {
                        0
                    } else {
                        cue.sheet.tracks.len() - 1
                    };
                    cue.jump_to(edge).is_some()
                } else {
                    false
                }
            } else {
                false
            }
        };
        if cue_stepped {
            play_active_cue_track(ui, st);
        }
        return cue_stepped;
    }

    let cur = st.current_path.borrow().clone();
    let shuffle = ui.get_shuffle_enabled();

    // 2. Плейлист (если в нём 2+ треков и текущий файл внутри, либо ничего ещё не открыто)
    let (_, queue, _) = st.library_store.snapshot();
    if !queue.is_empty() {
        let queue_paths: Vec<String> = queue.iter().map(|e| e.path.clone()).collect();
        let cur_key = path_key(&cur);
        let in_queue = cur.is_empty() || queue_paths.iter().any(|p| path_key(p) == cur_key);
        if in_queue && (queue_paths.len() > 1 || cur.is_empty()) {
            if let Some(target) = pick_step_target(&queue_paths, &cur, delta, wrap, shuffle) {
                open_media_path_keep_playlist(Path::new(&target), ui, st);
                return true;
            }
            return false;
        }
    }

    // 3. Соседние файлы того же типа в текущей папке (серии в папке / треки в альбоме)
    let siblings = collect_sibling_media_paths(&cur);
    if siblings.len() > 1 {
        if let Some(target) = pick_step_target(&siblings, &cur, delta, wrap, shuffle) {
            open_media_path(Path::new(&target), ui, st);
            return true;
        }
        return false;
    }

    // 4. Текущий список Библиотеки (если файл в папке один или ничего не открыто)
    let lib_paths = collect_library_view_paths(st, &cur);
    if let Some(target) = pick_step_target(&lib_paths, &cur, delta, wrap, shuffle) {
        let p = PathBuf::from(&target);
        if p.exists() {
            open_media_path(&p, ui, st);
            return true;
        }
    }

    false
}

/// Переход к следующему треку/серии (`.cue` -> плейлист -> папка -> Библиотека).
pub(crate) fn step_playlist_next(ui: &MainWindow, st: &AppState, wrap: bool) -> bool {
    step_playlist_dir(ui, st, 1, wrap)
}

/// Переход к предыдущему треку/серии (`.cue` -> плейлист -> папка -> Библиотека).
pub(crate) fn step_playlist_prev(ui: &MainWindow, st: &AppState, wrap: bool) -> bool {
    step_playlist_dir(ui, st, -1, wrap)
}

/// Автоматический переход к следующему треку (`.cue` или плейлист) при окончании текущего файла.
pub(crate) fn advance_playlist_auto(ui: &MainWindow, st: &AppState) -> bool {
    let repeat_all = ui.get_repeat_mode() == 2;
    step_playlist_next(ui, st, repeat_all)
}

fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut da = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        da.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut db = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        db.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let ta = da.trim_start_matches('0');
                let tb = db.trim_start_matches('0');
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(ca), Some(cb)) => {
                ia.next();
                ib.next();
                let ord = ca.to_lowercase().cmp(cb.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn path_dedup_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(target_os = "windows")]
    {
        s.to_lowercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        s.into_owned()
    }
}

fn file_name_str(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

const MAX_SCAN_DEPTH: usize = 12;
const MAX_SCAN_DIRS: usize = 2_500;
const MAX_SCAN_FILES: usize = 5_000;

struct ScanBudget {
    dirs_left: usize,
    files_left: usize,
}

impl ScanBudget {
    fn new() -> Self {
        Self {
            dirs_left: MAX_SCAN_DIRS,
            files_left: MAX_SCAN_FILES,
        }
    }
}

/// Отличает реальное видео MPEG-TS (`.ts` / `.m2ts`) от исходников TypeScript (`.ts` / `.d.ts`)
/// по sync-байту `0x47` на стандартных шагах пакетов (188 / 192 / 204 байта).
fn is_mpeg_ts_file(path: &Path) -> bool {
    let name = file_name_str(path).to_ascii_lowercase();
    if name.ends_with(".d.ts") {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 409];
    let mut read = 0usize;
    while read < buf.len() {
        match std::io::Read::read(&mut f, &mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return false,
        }
    }
    let is_188 = read >= 377 && buf[0] == 0x47 && buf[188] == 0x47 && buf[376] == 0x47;
    let is_192 = read >= 389 && buf[4] == 0x47 && buf[196] == 0x47 && buf[388] == 0x47;
    let is_204 = read >= 205 && buf[0] == 0x47 && buf[204] == 0x47;
    is_188 || is_192 || is_204
}

fn is_playable_media_file(path: &Path) -> bool {
    if !has_ext(path, MEDIA_EXTS) {
        return false;
    }
    if has_ext(path, &["ts"]) {
        return is_mpeg_ts_file(path);
    }
    true
}

fn should_skip_scan_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name.starts_with('.') || name.starts_with('$') {
        return true;
    }
    let low = name.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "appdata"
            | "application data"
            | "local settings"
            | "node_modules"
            | "__pycache__"
            | "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "system volume information"
            | "recovery"
            | "perflogs"
            | "msocache"
            | "onedrivetemp"
            | "cookies"
            | "nethood"
            | "printhood"
            | "recent"
            | "sendto"
            | "start menu"
            | "templates"
    ) {
        return true;
    }
    dir.join("CACHEDIR.TAG").is_file()
}

fn collect_dir_recursive(
    dir: &Path,
    depth: usize,
    budget: &mut ScanBudget,
    out: &mut Vec<PathBuf>,
) {
    if depth > MAX_SCAN_DEPTH || budget.dirs_left == 0 || budget.files_left == 0 {
        return;
    }
    if depth > 0 && should_skip_scan_dir(dir) {
        return;
    }
    budget.dirs_left -= 1;

    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };

    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    let mut cue_files = Vec::new();

    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() && !ft.is_symlink() {
            if !should_skip_scan_dir(&path) {
                subdirs.push(path);
            }
        } else if ft.is_file() {
            if mod_audio::is_cue_path(&path) {
                cue_files.push(path);
            } else if is_playable_media_file(&path) {
                if has_ext(&path, AUDIO_EXTS) && is_empty_htoa_audio(&path) {
                    continue;
                }
                files.push(path);
            }
        }
    }

    let mut excluded_images: HashSet<String> = HashSet::new();
    let mut kept_cues: Vec<PathBuf> = Vec::new();

    for cue_path in cue_files {
        let Ok(sheet) = mod_audio::parse_cue_file(&cue_path) else {
            continue;
        };
        let unique_targets: HashSet<String> = sheet
            .tracks
            .iter()
            .filter(|t| t.file_path.exists())
            .map(|t| path_dedup_key(&t.file_path))
            .collect();

        if sheet.tracks.len() >= 2 && unique_targets.len() == 1 {
            excluded_images.extend(unique_targets);
            kept_cues.push(cue_path);
        }
    }

    let mut dir_media: Vec<PathBuf> = files
        .into_iter()
        .filter(|p| !excluded_images.contains(&path_dedup_key(p)))
        .collect();
    dir_media.extend(kept_cues);
    dir_media.sort_by(|a, b| natural_cmp(&file_name_str(a), &file_name_str(b)));

    let take = dir_media.len().min(budget.files_left);
    out.extend(dir_media.into_iter().take(take));
    budget.files_left -= take;
    if budget.files_left == 0 {
        return;
    }

    subdirs.sort_by(|a, b| natural_cmp(&file_name_str(a), &file_name_str(b)));
    for sub in subdirs {
        collect_dir_recursive(&sub, depth + 1, budget, out);
        if budget.dirs_left == 0 || budget.files_left == 0 {
            break;
        }
    }
}

/// Собирает поддерживаемые медиафайлы из списка файлов и папок в естественном порядке.
pub(crate) fn collect_media_from_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut raw = Vec::new();
    let mut loose_files = Vec::new();
    let mut dirs = Vec::new();

    for p in paths {
        if p.is_dir() {
            dirs.push(p.clone());
        } else if p.is_file() && (is_playable_media_file(p) || mod_audio::is_cue_path(p)) {
            loose_files.push(p.clone());
        }
    }

    loose_files.sort_by(|a, b| natural_cmp(&file_name_str(a), &file_name_str(b)));
    raw.extend(loose_files);

    dirs.sort_by(|a, b| natural_cmp(&file_name_str(a), &file_name_str(b)));
    let mut budget = ScanBudget::new();
    for dir in dirs {
        collect_dir_recursive(&dir, 0, &mut budget, &mut raw);
        if budget.dirs_left == 0 || budget.files_left == 0 {
            break;
        }
    }

    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(raw.len());
    for p in raw {
        if seen.insert(path_dedup_key(&p)) {
            deduped.push(p);
        }
    }
    deduped
}

/// Загружает папку во временный («Текущий») плейлист и сразу запускает первый трек/серию,
/// не затрагивая сохранённые пользовательские плейлисты.
pub(crate) fn open_folder_as_playlist(dir: &Path, ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let files = collect_media_from_paths(&[dir.to_path_buf()]);
    if files.is_empty() {
        ui.set_status_text(
            if en {
                "No media files found in folder"
            } else {
                "В папке не найдено медиафайлов"
            }
            .into(),
        );
        return;
    }

    let folder_name = file_name_str(dir);
    *st.playlist_title.borrow_mut() = folder_name.clone();
    st.library_store.replace_temp_playlist(&files, &folder_name);
    ui.global::<PlaylistState>().set_inline_hidden(false);
    open_media_path_keep_playlist(&files[0], ui, st);
    ui.set_active_nav(0);
    let msg = if en {
        format!(
            "Folder \"{folder_name}\": {} items in playlist",
            files.len()
        )
    } else {
        format!("Папка «{folder_name}»: {} в плейлисте", files.len())
    };
    ui.set_status_text(msg.into());
}

/// Обрабатывает Drag & Drop файлов, папок и субтитров (в главное окно или в `PlaylistWindow`).
pub(crate) fn handle_dropped_paths(paths: &[PathBuf], ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let mut subs = Vec::new();
    let mut media_inputs = Vec::new();
    let mut first_dir: Option<PathBuf> = None;

    for p in paths {
        if p.is_file() && has_ext(p, SUB_EXTS) {
            subs.push(p.clone());
        } else {
            if p.is_dir() && first_dir.is_none() {
                first_dir = Some(p.clone());
            }
            media_inputs.push(p.clone());
        }
    }

    for sub in subs {
        match st
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_subtitle_file(&sub)
        {
            Ok(name) => {
                let msg = if en {
                    format!("Subtitles: {name}")
                } else {
                    format!("Субтитры: {name}")
                };
                ui.set_status_text(msg.into());
            }
            Err(err) => error!("sub-add failed: {err}"),
        }
    }

    let media = collect_media_from_paths(&media_inputs);
    if media.is_empty() {
        if first_dir.is_some() {
            ui.set_status_text(
                if en {
                    "No media files found in dropped folder"
                } else {
                    "В перетащенной папке не найдено медиафайлов"
                }
                .into(),
            );
        }
        return;
    }

    let replace_queue = first_dir.is_some() || media.len() > 1;
    if replace_queue {
        let title = first_dir
            .as_deref()
            .map(file_name_str)
            .or_else(|| {
                media[0]
                    .parent()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        *st.playlist_title.borrow_mut() = title.clone();
        st.library_store.replace_temp_playlist(&media, &title);
        ui.global::<PlaylistState>().set_inline_hidden(false);
        open_media_path_keep_playlist(&media[0], ui, st);
        ui.set_active_nav(0);
        let msg = if !title.is_empty() {
            if en {
                format!("Playlist \"{title}\": {} tracks", media.len())
            } else {
                format!("Плейлист «{title}»: {} треков", media.len())
            }
        } else if en {
            format!("Playlist: {} tracks", media.len())
        } else {
            format!("Плейлист: {} треков", media.len())
        };
        ui.set_status_text(msg.into());
    } else {
        open_media_path(&media[0], ui, st);
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use mod_library::LibraryEntry;

    use super::{
        build_playlist_rows, collect_media_from_paths, collect_sibling_media_paths, natural_cmp,
        resolve_queue_step_index,
    };

    #[test]
    fn build_playlist_rows_groups_folders_and_preserves_indices_when_collapsed() {
        let mk = |path: &str, title: &str| LibraryEntry {
            path: path.into(),
            title: title.into(),
            last_position: 0.0,
            duration: 180.0,
        };

        // Одиночный файл — без лишней шапки группы
        let single = vec![mk(r"D:\AlbumA\01.mp3", "01.mp3")];
        let (rows, distinct) = build_playlist_rows(&single, "", None, |_| false);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].is_group);
        assert_eq!(distinct, 1);

        // Две папки, первая свёрнута, активный трек внутри первой
        let multi = vec![
            mk(r"D:\AlbumA\01.mp3", "01.mp3"),
            mk(r"D:\AlbumA\02.mp3", "02.mp3"),
            mk(r"D:\AlbumB\10.mp3", "10.mp3"),
        ];
        let active_key = mod_library::indexer::path_key(r"D:\AlbumA\02.mp3");
        let a_key = mod_library::folder_group_info(r"D:\AlbumA\01.mp3").0;
        let (rows_open, distinct_open) = build_playlist_rows(&multi, &active_key, None, |_| false);
        assert_eq!(distinct_open, 2);
        assert_eq!(rows_open.len(), 5);
        assert!(rows_open[0].is_group && rows_open[0].active && rows_open[0].group_count == 2);
        assert_eq!(rows_open[1].index, 0);
        assert_eq!(rows_open[2].index, 1);
        assert!(rows_open[2].active);
        assert!(rows_open[3].is_group && !rows_open[3].active);
        assert_eq!(rows_open[4].index, 2);
        assert_eq!(rows_open[4].number.as_str(), "01");

        let (rows_collapsed, _) = build_playlist_rows(&multi, &active_key, None, |k| k == a_key);
        assert_eq!(rows_collapsed.len(), 3);
        assert!(rows_collapsed[0].is_group && rows_collapsed[0].group_collapsed);
        assert!(rows_collapsed[0].active);
        assert!(rows_collapsed[1].is_group);
        assert_eq!(rows_collapsed[2].index, 2);
    }

    #[test]
    fn queue_step_is_symmetric_and_ignores_unrelated_file() {
        let q = vec![
            r"D:\Music\01.flac".to_string(),
            r"D:\Music\02.flac".to_string(),
            r"D:\Music\03.flac".to_string(),
        ];
        assert_eq!(
            resolve_queue_step_index(&q, r"d:/music/01.flac", 1, true),
            Some(1)
        );
        assert_eq!(
            resolve_queue_step_index(&q, r"d:/music/02.flac", -1, true),
            Some(0)
        );
        assert_eq!(
            resolve_queue_step_index(&q, r"D:\Music\01.flac", -1, true),
            Some(2)
        );
        assert_eq!(
            resolve_queue_step_index(&q, r"D:\Music\03.flac", 1, true),
            Some(0)
        );
        assert_eq!(
            resolve_queue_step_index(&q, r"D:\Music\03.flac", 1, false),
            None
        );
        assert_eq!(
            resolve_queue_step_index(&q, r"D:\Movies\film.mkv", 1, true),
            None
        );
        assert_eq!(
            resolve_queue_step_index(&q, r"D:\Movies\film.mkv", -1, true),
            None
        );
    }

    #[test]
    fn natural_sort_orders_track_numbers_and_cyrillic() {
        let mut names = vec![
            "10. Finale.flac",
            "2. Second.flac",
            "1. Intro.flac",
            "03. Third.flac",
            "Трек 12.mp3",
            "Трек 2.mp3",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "1. Intro.flac",
                "2. Second.flac",
                "03. Third.flac",
                "10. Finale.flac",
                "Трек 2.mp3",
                "Трек 12.mp3",
            ]
        );
        assert_eq!(natural_cmp("Track 10", "Track 2"), Ordering::Greater);
    }

    #[test]
    fn collect_folder_handles_monolithic_and_multifile_cue() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("opvs_folder_test_{stamp}"));
        let mono_dir = root.join("01_MonoAlbum");
        let split_dir = root.join("02_SplitAlbum");
        fs::create_dir_all(&mono_dir).unwrap();
        fs::create_dir_all(&split_dir).unwrap();

        fs::write(mono_dir.join("album.flac"), b"dummy").unwrap();
        fs::write(mono_dir.join("cover.jpg"), b"dummy").unwrap();
        fs::write(
            mono_dir.join("album.cue"),
            "TITLE \"Mono\"\nFILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 03:00:00\n",
        )
        .unwrap();

        fs::write(split_dir.join("10. Outro.flac"), b"dummy").unwrap();
        fs::write(split_dir.join("2. Mid.flac"), b"dummy").unwrap();
        fs::write(split_dir.join("1. Start.flac"), b"dummy").unwrap();
        fs::write(
            split_dir.join("split.cue"),
            "TITLE \"Split\"\nFILE \"1. Start.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\nFILE \"2. Mid.flac\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let collected = collect_media_from_paths(std::slice::from_ref(&root));
        let names: Vec<String> = collected
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            names,
            vec![
                "album.cue",
                "1. Start.flac",
                "2. Mid.flac",
                "10. Outro.flac"
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sibling_media_paths_filter_by_type_and_sort_naturally() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("opvs_siblings_test_{stamp}"));
        fs::create_dir_all(&dir).unwrap();

        let ep1 = dir.join("Show - 1.mkv");
        let ep2 = dir.join("Show - 2.mkv");
        let ep10 = dir.join("Show - 10.mkv");
        let ost1 = dir.join("01. OP.flac");
        let ost2 = dir.join("02. ED.mp3");
        let cue = dir.join("ost.cue");
        let sub = dir.join("Show - 1.ass");

        for p in [&ep1, &ep2, &ep10, &ost1, &ost2, &cue, &sub] {
            fs::write(p, b"x").unwrap();
        }

        let vid_names: Vec<String> = collect_sibling_media_paths(&ep1.to_string_lossy())
            .into_iter()
            .map(|p| {
                std::path::Path::new(&p)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            vid_names,
            vec!["Show - 1.mkv", "Show - 2.mkv", "Show - 10.mkv"]
        );

        let aud_names: Vec<String> = collect_sibling_media_paths(&ost1.to_string_lossy())
            .into_iter()
            .map(|p| {
                std::path::Path::new(&p)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(aud_names, vec!["01. OP.flac", "02. ED.mp3"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn htoa_empty_pregap_is_filtered_from_folder_and_siblings() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("opvs_htoa_pl_test_{stamp}"));
        fs::create_dir_all(&dir).unwrap();

        let empty_htoa = dir.join("00. (HTOA).flac");
        let real_htoa = dir.join("00. Bonus (HTOA).flac");
        let track1 = dir.join("01. First.flac");

        fs::write(&empty_htoa, b"stub").unwrap();
        fs::write(&real_htoa, vec![0u8; 80 * 1024]).unwrap();
        fs::write(&track1, b"t1").unwrap();

        let from_dir: Vec<String> = collect_media_from_paths(std::slice::from_ref(&dir))
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(from_dir, vec!["00. Bonus (HTOA).flac", "01. First.flac"]);

        let siblings: Vec<String> = collect_sibling_media_paths(&track1.to_string_lossy())
            .into_iter()
            .map(|p| {
                std::path::Path::new(&p)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(siblings, vec!["00. Bonus (HTOA).flac", "01. First.flac"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_scan_skips_hidden_system_dirs_and_typescript_ts_files() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("opvs_drop_guard_test_{stamp}"));

        for sub in [
            ".cargo",
            "AppData",
            "node_modules",
            "build_cache",
            "music",
            "src",
            "video",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }

        fs::write(root.join(".cargo/metadata-only.flac"), b"junk").unwrap();
        fs::write(root.join("AppData/sound.mp3"), b"junk").unwrap();
        fs::write(root.join("node_modules/beep.wav"), b"junk").unwrap();
        fs::write(root.join("build_cache/CACHEDIR.TAG"), b"Signature").unwrap();
        fs::write(root.join("build_cache/cached.flac"), b"junk").unwrap();
        fs::write(root.join("src/client.gen.d.ts"), b"export type X = number;").unwrap();
        fs::write(root.join("src/app.ts"), b"export const answer = 42;\n").unwrap();
        fs::write(root.join("music/01. Track.flac"), b"real").unwrap();

        let mut mpeg_ts = vec![0u8; 188 * 3];
        mpeg_ts[0] = 0x47;
        mpeg_ts[188] = 0x47;
        mpeg_ts[376] = 0x47;
        fs::write(root.join("video/clip.ts"), &mpeg_ts).unwrap();

        let names: Vec<String> = collect_media_from_paths(std::slice::from_ref(&root))
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["01. Track.flac", "clip.ts"]);

        let _ = fs::remove_dir_all(&root);
    }
}
