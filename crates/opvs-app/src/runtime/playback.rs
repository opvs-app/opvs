use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mod_p2p_stream::MeshRole;
use mod_party::SyncCommand;
use mod_web::WebAppMediaCmd;
use opvs_core::OpvsEvent;
use opvs_ui::{ControlState, MainWindow, Theme, Tr, TrackItem};
use slint::{ComponentHandle, PhysicalSize, Timer};
use tracing::{error, info, warn};

use super::net_handlers::{broadcast_sync, is_guest_locked, stop_p2p_stream};
use super::playlist::{
    open_folder_as_playlist, step_playlist_next, step_playlist_prev, sync_playlist_audio,
    sync_playlist_playing, sync_playlist_window_theme,
};
use super::ui_sync::{
    persist_app_config_now, sync_all_ui, sync_folder_trees_ui, sync_indexer_ui, sync_library_ui,
    sync_turn_ui, update_progress_in_models,
};
use crate::audio_bridge::ActiveCueState;
use crate::web_bridge;
use crate::{
    format_time, has_ext, AppState, SavedWindowState, StepHoldState, AUDIO_EXTS, MEDIA_EXTS,
};

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

fn tr<'a>(en: bool, en_text: &'a str, ru_text: &'a str) -> &'a str {
    if en {
        en_text
    } else {
        ru_text
    }
}

fn theme_wave_palette(ui: &MainWindow) -> ([u8; 3], bool) {
    let theme = ui.global::<Theme>();
    let acc = theme.get_accent();
    ([acc.red(), acc.green(), acc.blue()], theme.get_is_light())
}

fn is_party_sync_active(ui: &MainWindow, st: &AppState) -> bool {
    let snap = st.party_store.snapshot();
    if !snap.is_in_shared_watch() || !ui.get_has_video() {
        return false;
    }
    !matches!(
        snap.active_watch_offer.as_ref().map(|o| o.kind),
        Some(mod_party::WatchShareKind::WebTheater)
    )
}

fn reset_audio_visuals(ui: &MainWindow, st: &AppState) {
    st.current_audio_bit_depth.set(None);
    ui.set_cover_lightbox_open(false);
    ui.set_has_audio_cover(false);
    ui.set_has_waveform(false);
    ui.set_audio_artist("".into());
    ui.set_audio_album("".into());
    ui.set_audio_tech_line("".into());
    ui.set_quality_hires(false);
}

/// Немедленно сохраняет позицию активного локального файла перед переключением или стопом.
fn flush_current_progress(ui: &MainWindow, st: &AppState) {
    if !ui.get_has_video()
        || ui.get_is_stopped()
        || st.active_cue.borrow().is_some()
        || (st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest)
        || !st.library_store.is_active()
    {
        return;
    }
    let cur = st.current_path.borrow().clone();
    if cur.is_empty() {
        return;
    }
    let m = st
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .metrics();
    if m.duration > 1.0 {
        st.library_store
            .save_progress_now(&cur, m.position, m.duration);
        update_progress_in_models(st, &cur, m.position, m.duration);
    }
}

fn sync_volume_across_windows(ui: &MainWindow, st: &AppState, vol: f32) {
    ui.set_volume(vol);
    ui.global::<ControlState>().set_volume(vol);
    if let Some(ctrl) = st.control_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        ctrl.global::<ControlState>().set_volume(vol);
    }
    sync_playlist_audio(ui, st, vol, ui.get_is_muted());
}

pub(super) fn sync_speed_across_windows(ui: &MainWindow, st: &AppState, spd: f32) {
    ui.global::<ControlState>().set_playback_speed(spd);
    if let Some(ctrl) = st.control_win.borrow().as_ref().and_then(|w| w.upgrade()) {
        ctrl.global::<ControlState>().set_playback_speed(spd);
    }
}

pub(super) fn reset_ab_loop_if_active(ui: &MainWindow) {
    if ui.global::<ControlState>().get_ab_status().as_str() != "A: —  |  B: —" {
        ui.global::<ControlState>().invoke_clear_ab_loop();
    }
}

/// Поднимает остановленный (`■`) трек/файл обратно с `00:00` без сброса обложки и волны.
fn resume_from_stopped(ui: &MainWindow, st: &AppState) -> bool {
    let en = is_en(st);
    if st.active_cue.borrow().is_some() {
        play_active_cue_track(ui, st);
        return !ui.get_is_stopped();
    }

    let cur = st.current_path.borrow().clone();
    if cur.is_empty() {
        return false;
    }
    let path = PathBuf::from(&cur);
    if !path.exists() {
        ui.set_status_text(tr(en, "File not found on disk", "Файл не найден на диске").into());
        return false;
    }

    match st
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_file_range(&path, None, None)
    {
        Ok(_) => {
            let now = Instant::now();
            st.last_top_activity.set(now);
            st.last_dock_activity.set(now);
            ui.set_is_stopped(false);
            ui.set_is_playing(true);
            ui.set_position(0.0);
            ui.set_pos_text("00:00".into());
            ui.set_status_text(tr(en, "Playing", "Воспроизведение").into());
            if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                st.stream_mesh.host_set_paused(false);
            }
            sync_playlist_playing(ui, st, true);
            st.bus
                .publish(OpvsEvent::PlaybackStateChanged { playing: true });
            ui.window().request_redraw();
            true
        }
        Err(err) => {
            error!("Failed to restart playback after stop: {err}");
            let msg = if en {
                format!("Error: {err}")
            } else {
                format!("Ошибка: {err}")
            };
            ui.set_status_text(msg.into());
            false
        }
    }
}

pub(super) fn play_active_cue_track(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let info = {
        let guard = st.active_cue.borrow();
        let Some(cue) = guard.as_ref() else { return };
        let Some(track) = cue.current_track() else {
            return;
        };
        (
            track.file_path.clone(),
            track.start_sec,
            ActiveCueState::track_end_sec(track),
            track.duration_sec.unwrap_or(0.0),
            cue.display_title(),
            cue.display_artist(),
            cue.sheet.title.clone(),
            cue.position_label(),
        )
    };
    let (file_path, start_sec, end_sec, track_dur, title, artist, album, pos_label) = info;
    if !file_path.exists() {
        let msg = if en {
            format!("CUE file not found: {}", file_path.display())
        } else {
            format!("Файл из CUE не найден: {}", file_path.display())
        };
        ui.set_status_text(msg.into());
        return;
    }

    match st
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_file_range(&file_path, Some(start_sec), end_sec)
    {
        Ok(_) => {
            reset_ab_loop_if_active(ui);
            let now = Instant::now();
            st.last_top_activity.set(now);
            st.last_dock_activity.set(now);
            ui.set_top_osd_visible(true);
            ui.set_dock_osd_visible(true);

            ui.set_media_title(title.into());
            ui.set_audio_artist(artist.into());
            ui.set_audio_album(album.into());
            ui.set_has_video(true);
            ui.set_is_audio_mode(true);
            ui.set_is_stopped(false);
            ui.set_is_playing(true);
            ui.set_skip_op_visible(false);
            ui.set_cover_lightbox_open(false);
            ui.set_position(0.0);
            ui.set_pos_text("00:00".into());
            if track_dur > 0.0 {
                ui.set_duration(track_dur as f32);
                ui.set_dur_text(format_time(track_dur).into());
            }
            ui.set_status_text(pos_label.into());
            ui.set_active_nav(0);

            // Запрашиваем обложку и срез волны ровно для границ текущего трека .cue без схлопывания бара
            let (accent_rgb, is_light) = theme_wave_palette(ui);
            let cue_range = end_sec.map(|e| (start_sec, e));
            st.audio_assets.borrow_mut().request(
                file_path,
                cue_range,
                accent_rgb,
                is_light,
                st.audio_asset_tx.clone(),
            );

            sync_library_ui(ui, st);
            ui.window().request_redraw();
        }
        Err(err) => {
            error!("Failed to open CUE track: {err}");
            let msg = if en {
                format!("CUE error: {err}")
            } else {
                format!("Ошибка CUE: {err}")
            };
            ui.set_status_text(msg.into());
        }
    }
}

pub(crate) fn open_media_path(path: &Path, ui: &MainWindow, st: &AppState) {
    open_media_path_impl(path, ui, st, true);
}

/// Открывает файл без авто-очистки текущего/сохранённого плейлиста
/// (переходы внутри плейлиста, открытие папки и перетаскивание группы).
pub(crate) fn open_media_path_keep_playlist(path: &Path, ui: &MainWindow, st: &AppState) {
    open_media_path_impl(path, ui, st, false);
}

fn open_media_path_impl(path: &Path, ui: &MainWindow, st: &AppState, replace_temp: bool) {
    let en = is_en(st);
    flush_current_progress(ui, st);
    web_bridge::close_web_session(ui, st);
    stop_p2p_stream(ui, st, true);
    st.scrub_preview.borrow_mut().clear();
    ui.set_has_scrub_preview(false);

    let path_str = path.to_string_lossy().into_owned();
    st.bus.publish(OpvsEvent::OpenFileRequested {
        path: path_str.clone(),
    });

    let was_audio = ui.get_has_video() && ui.get_is_audio_mode();

    if mod_audio::is_cue_path(path) {
        match mod_audio::parse_cue_file(path) {
            Ok(mut sheet) => {
                sheet.fill_last_track_durations(|p| {
                    mod_audio::read_audio_metadata(p, 0)
                        .ok()
                        .map(|m| m.duration_sec)
                });
                if replace_temp {
                    st.playlist_title.borrow_mut().clear();
                    st.library_store
                        .replace_temp_playlist(&[path.to_path_buf()], "");
                }
                let _ = st.library_store.record_opened(path);
                *st.current_path.borrow_mut() = path_str;
                *st.last_direct_stream_url.borrow_mut() = None;
                if !was_audio {
                    reset_audio_visuals(ui, st);
                } else {
                    st.current_audio_bit_depth.set(None);
                    ui.set_quality_hires(false);
                }
                *st.active_cue.borrow_mut() = Some(ActiveCueState::from_sheet(sheet));
                play_active_cue_track(ui, st);
            }
            Err(err) => {
                error!("Failed to parse CUE sheet: {err}");
                let msg = if en {
                    format!("CUE error: {err}")
                } else {
                    format!("Ошибка CUE: {err}")
                };
                ui.set_status_text(msg.into());
            }
        }
        return;
    }

    let resume_pos = {
        let key = mod_library::indexer::path_key(&path_str);
        let (_, _, history) = st.library_store.snapshot();
        history
            .iter()
            .find(|e| mod_library::indexer::path_key(&e.path) == key)
            .filter(|e| mod_library::should_remember_resume(e.last_position, e.duration))
            .map(|e| e.last_position)
    };
    let res = st
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_file_at(path, resume_pos);

    match res {
        Ok(name) => {
            *st.active_cue.borrow_mut() = None;
            let _ = st.library_store.record_opened(path);
            reset_ab_loop_if_active(ui);
            if replace_temp {
                st.playlist_title.borrow_mut().clear();
                st.library_store
                    .replace_temp_playlist(&[path.to_path_buf()], "");
            }
            *st.current_path.borrow_mut() = path_str;
            *st.last_direct_stream_url.borrow_mut() = None;
            let now = Instant::now();
            st.last_top_activity.set(now);
            st.last_dock_activity.set(now);
            ui.set_top_osd_visible(true);
            ui.set_dock_osd_visible(true);
            let is_audio = has_ext(path, AUDIO_EXTS);
            let start_pos = resume_pos.unwrap_or(0.0);
            ui.set_media_title(name.into());
            ui.set_has_video(true);
            ui.set_is_audio_mode(is_audio);
            ui.set_is_stopped(false);
            ui.set_is_playing(true);
            ui.set_position(start_pos as f32);
            ui.set_duration(0.0);
            ui.set_pos_text(format_time(start_pos).into());
            ui.set_dur_text("00:00".into());
            ui.set_skip_op_visible(false);
            ui.set_cover_lightbox_open(false);
            let status = match (en, resume_pos) {
                (true, Some(pos)) => format!("Resuming from {}", format_time(pos)),
                (false, Some(pos)) => format!("Продолжение с {}", format_time(pos)),
                (true, None) => "Playing".into(),
                (false, None) => "Воспроизведение".into(),
            };
            ui.set_status_text(status.into());

            if is_audio {
                // При переходе аудио -> аудио не схлопываем PlayerBar и обложку:
                // фоновый поток бесшовно подменит их по готовности.
                if !was_audio {
                    reset_audio_visuals(ui, st);
                } else {
                    st.current_audio_bit_depth.set(None);
                    ui.set_quality_hires(false);
                }
                if ui.get_active_nav() == 2 {
                    ui.set_active_nav(0);
                }
                let (accent_rgb, is_light) = theme_wave_palette(ui);
                st.audio_assets.borrow_mut().request(
                    path.to_path_buf(),
                    None,
                    accent_rgb,
                    is_light,
                    st.audio_asset_tx.clone(),
                );
            } else {
                reset_audio_visuals(ui, st);
                st.audio_assets.borrow_mut().cancel_current();
                ui.set_active_nav(0);
            }

            sync_library_ui(ui, st);
            ui.window().request_redraw();
        }
        Err(err) => {
            error!("Failed to open media file: {err}");
            let msg = if en {
                format!("Error: {err}")
            } else {
                format!("Ошибка: {err}")
            };
            ui.set_status_text(msg.into());
        }
    }
}

pub(super) fn apply_sync_command(
    ui: &MainWindow,
    st: &AppState,
    cmd: SyncCommand,
    one_way_sec: f64,
    sync_speed: &mut f64,
) {
    let en = is_en(st);
    if !ui.get_has_video() {
        if let SyncCommand::MediaChanged { title, .. } = cmd {
            let msg = if en {
                format!("Room opened file: {title}")
            } else {
                format!("В комнате открыт файл: {title}")
            };
            ui.set_status_text(msg.into());
        }
        return;
    }

    if ui.get_is_stopped() {
        if matches!(cmd, SyncCommand::Play { .. } | SyncCommand::Seek { .. }) {
            if !resume_from_stopped(ui, st) {
                return;
            }
        } else {
            return;
        }
    }

    let is_p2p_host = st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host;
    let Ok(mut p) = st.player.try_lock() else {
        return;
    };
    let m = p.metrics();
    let clamp_pos = |pos: f64| -> f64 {
        if m.duration > 0.0 {
            pos.clamp(0.0, m.duration)
        } else {
            pos.max(0.0)
        }
    };

    let base_rate = {
        let r = ui.global::<ControlState>().get_playback_speed() as f64;
        if r.is_finite() && (0.25..=4.0).contains(&r) {
            r
        } else {
            1.0
        }
    };
    let ow = if one_way_sec.is_finite() {
        one_way_sec.clamp(0.0, 5.0)
    } else {
        0.0
    };

    match cmd {
        SyncCommand::Play { position, .. } => {
            if !position.is_finite() {
                return;
            }
            let target_pos = clamp_pos(position + ow * base_rate);
            if !is_p2p_host && (target_pos - m.position).abs() > 0.35 {
                let _ = p.seek_absolute(target_pos);
            }
            if (*sync_speed - base_rate).abs() > 0.001 {
                let _ = p.set_speed(base_rate);
                *sync_speed = base_rate;
            }
            if p.set_paused(false).is_ok() {
                if is_p2p_host {
                    st.stream_mesh.host_set_paused(false);
                }
                let shown_pos = if is_p2p_host { m.position } else { target_pos };
                ui.set_is_playing(true);
                ui.set_position(shown_pos as f32);
                ui.set_pos_text(format_time(shown_pos).into());
                ui.set_status_text(tr(en, "Syncplay: Play", "Syncplay: Старт").into());
            }
        }
        SyncCommand::Pause { position, .. } => {
            if !position.is_finite() {
                return;
            }
            if (*sync_speed - base_rate).abs() > 0.001 {
                let _ = p.set_speed(base_rate);
                *sync_speed = base_rate;
            }
            if p.set_paused(true).is_ok() {
                let target_pos = clamp_pos(position);
                if !is_p2p_host && (target_pos - m.position).abs() > 0.25 {
                    let _ = p.seek_absolute(target_pos);
                }
                if is_p2p_host {
                    st.stream_mesh.host_set_paused(true);
                }
                let shown_pos = if is_p2p_host { m.position } else { target_pos };
                ui.set_is_playing(false);
                ui.set_position(shown_pos as f32);
                ui.set_pos_text(format_time(shown_pos).into());
                ui.set_status_text(tr(en, "Syncplay: Pause", "Syncplay: Пауза").into());
            }
        }
        SyncCommand::Seek { position, .. } => {
            if !position.is_finite() {
                return;
            }
            if (*sync_speed - base_rate).abs() > 0.001 {
                let _ = p.set_speed(base_rate);
                *sync_speed = base_rate;
            }
            let target = clamp_pos(position);
            if p.seek_absolute(target).is_ok() {
                if is_p2p_host {
                    let _ = st.stream_mesh.host_seek(target);
                }
                ui.set_position(target as f32);
                ui.set_pos_text(format_time(target).into());
                let msg = if en {
                    format!("Syncplay: seek to {}", format_time(target))
                } else {
                    format!("Syncplay: переход на {}", format_time(target))
                };
                ui.set_status_text(msg.into());
            }
        }
        SyncCommand::Rate { rate, .. } => {
            if rate.is_finite() && (0.25..=4.0).contains(&rate) && p.set_speed(rate).is_ok() {
                *sync_speed = rate;
                drop(p);
                sync_speed_across_windows(ui, st, rate as f32);
                let msg = if en {
                    format!("Syncplay: speed {rate:.2}x")
                } else {
                    format!("Syncplay: скорость {rate:.2}x")
                };
                ui.set_status_text(msg.into());
            }
        }
        SyncCommand::StatePing {
            position,
            paused,
            rate,
            ..
        } => {
            if !position.is_finite() {
                return;
            }
            if m.paused != paused {
                let _ = p.set_paused(paused);
                ui.set_is_playing(!paused);
            }
            let eff_rate = if rate.is_finite() && (0.25..=4.0).contains(&rate) {
                rate
            } else {
                base_rate
            };
            if (eff_rate - base_rate).abs() > 0.005 {
                sync_speed_across_windows(ui, st, eff_rate as f32);
            }
            let compensated = if paused {
                clamp_pos(position)
            } else {
                clamp_pos(position + ow * eff_rate)
            };
            let drift = compensated - m.position;
            if paused {
                if (*sync_speed - eff_rate).abs() > 0.001 {
                    let _ = p.set_speed(eff_rate);
                    *sync_speed = eff_rate;
                }
                if drift.abs() > 0.5 {
                    let _ = p.seek_absolute(compensated);
                }
            } else if drift.abs() > 1.5 {
                let _ = p.seek_absolute(compensated);
                let _ = p.set_speed(eff_rate);
                *sync_speed = eff_rate;
                info!(drift_sec = drift, "Syncplay: hard position correction");
                let msg = if en {
                    format!("Syncplay: caught up to host ({:+.1}s)", drift)
                } else {
                    format!("Syncplay: догнал хоста ({:+.1}с)", drift)
                };
                ui.set_status_text(msg.into());
            } else if drift.abs() > 0.15 {
                let target_speed =
                    (eff_rate * (1.0 + (drift * 0.12).clamp(-0.06, 0.06))).clamp(0.25, 4.0);
                if (target_speed - *sync_speed).abs() > 0.005 && p.set_speed(target_speed).is_ok() {
                    *sync_speed = target_speed;
                }
            } else if (*sync_speed - eff_rate).abs() > 0.001 {
                let _ = p.set_speed(eff_rate);
                *sync_speed = eff_rate;
            }
        }
        SyncCommand::MediaChanged { title, .. } => {
            let msg = if en {
                format!("Room opened file: {title}")
            } else {
                format!("В комнате открыт файл: {title}")
            };
            ui.set_status_text(msg.into());
        }
        SyncCommand::StreamUrl { .. } | SyncCommand::WebUrl { .. } => {}
    }
}

fn do_toggle_play(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    if !ui.get_has_video() {
        if st.web_store.snapshot().webapp.is_some() {
            let _ = st.web_host.send_webapp_cmd(WebAppMediaCmd::TogglePlay);
        }
        return;
    }
    let party_sync = is_party_sync_active(ui, st);
    if party_sync && is_guest_locked(&st.party_store) {
        ui.set_status_text(
            tr(
                en,
                "Controls locked by host",
                "Управление заблокировано хостом",
            )
            .into(),
        );
        return;
    }

    if ui.get_is_stopped() {
        if resume_from_stopped(ui, st) && party_sync {
            broadcast_sync(
                st,
                SyncCommand::Play {
                    position: 0.0,
                    seq: 0,
                },
            );
        }
        return;
    }

    let is_p2p_guest = st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest;
    if is_p2p_guest {
        let want_playing = !ui.get_is_playing();
        let pos = ui.get_position() as f64;
        let cmd = if want_playing {
            SyncCommand::Play {
                position: pos,
                seq: 0,
            }
        } else {
            SyncCommand::Pause {
                position: pos,
                seq: 0,
            }
        };
        broadcast_sync(st, cmd);
        ui.set_status_text(if want_playing {
            tr(
                en,
                "P2P: requesting play from host...",
                "P2P: запрос старта у хоста...",
            )
            .into()
        } else {
            tr(
                en,
                "P2P: requesting pause from host...",
                "P2P: запрос паузы у хоста...",
            )
            .into()
        });
        return;
    }

    let is_p2p_host = st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host;

    let (res, pos) = {
        let mut p = st.player.lock().unwrap_or_else(|e| e.into_inner());
        let r = p.toggle_play();
        let pos = p.metrics().position;
        (r, pos)
    };
    match res {
        Ok(playing) => {
            st.bus.publish(OpvsEvent::PlaybackStateChanged { playing });
            ui.set_is_playing(playing);
            sync_playlist_playing(ui, st, playing);
            ui.set_status_text(if playing {
                tr(en, "Playing", "Воспроизведение").into()
            } else {
                tr(en, "Paused", "Пауза").into()
            });
            if is_p2p_host {
                st.stream_mesh.host_set_paused(!playing);
            }
            if party_sync {
                let cmd = if playing {
                    SyncCommand::Play {
                        position: pos,
                        seq: 0,
                    }
                } else {
                    SyncCommand::Pause {
                        position: pos,
                        seq: 0,
                    }
                };
                broadcast_sync(st, cmd);
            }
        }
        Err(err) => {
            error!("toggle_play error: {err}");
            let msg = if en {
                format!("Error: {err}")
            } else {
                format!("Ошибка: {err}")
            };
            ui.set_status_text(msg.into());
        }
    }
}

/// Кнопка `▶`: из паузы — продолжает; из стопа — запускает с `00:00`;
/// во время воспроизведения — перезапускает текущий файл с `00:00`.
fn do_play_clicked(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    if !ui.get_has_video() {
        if st.web_store.snapshot().webapp.is_some() {
            let _ = st.web_host.send_webapp_cmd(WebAppMediaCmd::TogglePlay);
            return;
        }
        let _ = step_playlist_next(ui, st, true);
        return;
    }

    let party_sync = is_party_sync_active(ui, st);
    if party_sync && is_guest_locked(&st.party_store) {
        ui.set_status_text(
            tr(
                en,
                "Controls locked by host",
                "Управление заблокировано хостом",
            )
            .into(),
        );
        return;
    }

    if ui.get_is_stopped() {
        if resume_from_stopped(ui, st) && party_sync {
            broadcast_sync(
                st,
                SyncCommand::Play {
                    position: 0.0,
                    seq: 0,
                },
            );
        }
        return;
    }

    if ui.get_is_playing() {
        do_seek_absolute(ui, st, 0.0, "play_restart");
        return;
    }

    do_toggle_play(ui, st);
}

/// Кнопка `⏸`: ставит/снимает паузу; в состоянии `Stop` ничего не делает.
fn do_pause_clicked(ui: &MainWindow, st: &AppState) {
    if !ui.get_has_video() {
        if st.web_store.snapshot().webapp.is_some() {
            let _ = st.web_host.send_webapp_cmd(WebAppMediaCmd::TogglePlay);
        }
        return;
    }
    if ui.get_is_stopped() {
        return;
    }
    do_toggle_play(ui, st);
}

/// Кнопка `■`: останавливает декодер и освобождает аудиовыход (`WASAPI Exclusive`),
/// сбрасывает таймкод в `00:00`, но оставляет сцену, обложку и волну на экране.
fn do_stop_clicked(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    if !ui.get_has_video() || ui.get_is_stopped() {
        return;
    }

    let party_sync = is_party_sync_active(ui, st);
    if party_sync && is_guest_locked(&st.party_store) {
        ui.set_status_text(
            tr(
                en,
                "Controls locked by host",
                "Управление заблокировано хостом",
            )
            .into(),
        );
        return;
    }

    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
        broadcast_sync(
            st,
            SyncCommand::Pause {
                position: 0.0,
                seq: 0,
            },
        );
        return;
    }

    let is_p2p_host = st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host;

    // Честный Stop: сбрасываем сохранённый resume этого файла в 00:00
    let cur_dur = {
        let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
        let d = p.metrics().duration;
        if d > 1.0 {
            d
        } else {
            ui.get_duration() as f64
        }
    };
    if st.active_cue.borrow().is_none() && cur_dur > 1.0 && st.library_store.is_active() {
        let cur = st.current_path.borrow().clone();
        if !cur.is_empty() {
            st.library_store.save_progress_now(&cur, 0.0, cur_dur);
            update_progress_in_models(st, &cur, 0.0, cur_dur);
        }
    }

    if let Err(err) = st.player.lock().unwrap_or_else(|e| e.into_inner()).stop() {
        error!("stop error: {err}");
        return;
    }
    st.scrub_preview.borrow_mut().clear();
    ui.set_has_scrub_preview(false);

    let now = Instant::now();
    st.last_top_activity.set(now);
    st.last_dock_activity.set(now);
    ui.set_top_osd_visible(true);
    ui.set_dock_osd_visible(true);
    ui.set_is_stopped(true);
    ui.set_is_playing(false);
    ui.set_position(0.0);
    ui.set_pos_text("00:00".into());
    ui.set_skip_op_visible(false);
    ui.set_status_text(tr(en, "Stopped", "Остановлено").into());
    sync_playlist_playing(ui, st, false);
    st.bus
        .publish(OpvsEvent::PlaybackStateChanged { playing: false });
    ui.window().request_redraw();

    if is_p2p_host {
        st.stream_mesh.host_set_paused(true);
        let _ = st.stream_mesh.host_seek(0.0);
    }
    if party_sync {
        broadcast_sync(
            st,
            SyncCommand::Pause {
                position: 0.0,
                seq: 0,
            },
        );
    }
}

fn do_step_prev(ui: &MainWindow, st: &AppState) {
    if !ui.get_has_video() && st.web_store.snapshot().webapp.is_some() {
        let _ = st.web_host.send_webapp_cmd(WebAppMediaCmd::Prev);
        return;
    }
    let _ = step_playlist_prev(ui, st, true);
}

fn do_step_next(ui: &MainWindow, st: &AppState) {
    if !ui.get_has_video() && st.web_store.snapshot().webapp.is_some() {
        let _ = st.web_host.send_webapp_cmd(WebAppMediaCmd::Next);
        return;
    }
    let _ = step_playlist_next(ui, st, true);
}

fn do_seek_absolute(ui: &MainWindow, st: &AppState, target: f64, label: &str) {
    let en = is_en(st);
    if !ui.get_has_video() || !target.is_finite() {
        return;
    }
    let party_sync = is_party_sync_active(ui, st);
    if party_sync && is_guest_locked(&st.party_store) {
        ui.set_status_text(
            tr(
                en,
                "Controls locked by host",
                "Управление заблокировано хостом",
            )
            .into(),
        );
        return;
    }

    if ui.get_is_stopped() && !resume_from_stopped(ui, st) {
        return;
    }

    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
        let dur = st.guest_stream_session.borrow().duration;
        let clamped = if dur > 0.0 {
            target.clamp(0.0, dur)
        } else {
            target.max(0.0)
        };
        broadcast_sync(
            st,
            SyncCommand::Seek {
                position: clamped,
                seq: 0,
            },
        );
        st.last_dock_activity.set(Instant::now());
        ui.set_dock_osd_visible(true);
        let msg = if en {
            format!("P2P: requesting seek to {}...", format_time(clamped))
        } else {
            format!("P2P: запрос перемотки на {}...", format_time(clamped))
        };
        ui.set_status_text(msg.into());
        return;
    }

    let cue_bounds = st.active_cue.borrow().as_ref().and_then(|cue| {
        let tr = cue.current_track()?;
        let dur = tr
            .duration_sec
            .unwrap_or_else(|| ui.get_duration().max(0.0) as f64);
        Some((tr.start_sec, dur))
    });

    let (ui_target, mpv_target) = if let Some((start_sec, track_dur)) = cue_bounds {
        let rel = if track_dur > 0.0 {
            target.clamp(0.0, track_dur)
        } else {
            target.max(0.0)
        };
        (rel, start_sec + rel)
    } else {
        let clean = target.max(0.0);
        (clean, clean)
    };

    let saved_dur = {
        let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = p.seek_absolute(mpv_target) {
            error!("{label} error: {err}");
            return;
        }
        p.metrics().duration
    };
    ui.set_position(ui_target as f32);
    ui.set_pos_text(format_time(ui_target).into());
    if cue_bounds.is_none() && saved_dur > 1.0 && st.library_store.is_active() {
        let cur = st.current_path.borrow().clone();
        if !cur.is_empty() {
            st.library_store
                .save_progress_now(&cur, ui_target, saved_dur);
            update_progress_in_models(st, &cur, ui_target, saved_dur);
        }
    }
    if st.stream_mesh.role() == MeshRole::Host && st.stream_mesh.is_active() {
        let _ = st.stream_mesh.host_seek(mpv_target);
    }
    if party_sync {
        broadcast_sync(
            st,
            SyncCommand::Seek {
                position: mpv_target,
                seq: 0,
            },
        );
    }
}

pub(super) fn do_seek_relative(ui: &MainWindow, st: &AppState, delta: f64, label: &str) {
    if !ui.get_has_video() || ui.get_is_stopped() || !delta.is_finite() {
        return;
    }
    if is_party_sync_active(ui, st) && is_guest_locked(&st.party_store) {
        let en = is_en(st);
        ui.set_status_text(
            tr(
                en,
                "Controls locked by host",
                "Управление заблокировано хостом",
            )
            .into(),
        );
        return;
    }

    let cue_bounds = st.active_cue.borrow().as_ref().and_then(|cue| {
        let tr = cue.current_track()?;
        Some((tr.start_sec, tr.duration_sec))
    });

    let target = if let Some((start_sec, opt_dur)) = cue_bounds {
        let m = st
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics();
        let dur = opt_dur.unwrap_or_else(|| (m.duration - start_sec).max(0.0));
        let rel_cur = (m.position - start_sec).max(0.0);
        let t = (rel_cur + delta).max(0.0);
        if dur > 0.0 {
            t.min(dur)
        } else {
            t
        }
    } else if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
        let m = st
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics();
        let (cur_pos, dur) = st
            .guest_stream_session
            .borrow_mut()
            .effective_timeline(m.position, m.duration);
        let t = (cur_pos + delta).max(0.0);
        if dur > 0.0 {
            t.min(dur)
        } else {
            t
        }
    } else {
        let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
        let m = p.metrics();
        let t = (m.position + delta).max(0.0);
        if m.duration > 0.0 {
            t.min(m.duration)
        } else {
            t
        }
    };
    do_seek_absolute(ui, st, target, label);
}

fn do_toggle_fullscreen(ui: &MainWindow, st: &AppState) {
    let win = ui.window();
    let next = !win.is_fullscreen();
    if !next && st.web_store.snapshot().fullscreen {
        let _ = st.web_host.exit_dom_fullscreen();
    }
    win.set_fullscreen(next);
    ui.set_is_fullscreen(next);
    if !next {
        ui.set_is_maximized(win.is_maximized());
        crate::win_drop::ensure_main_window_frame();
    }
}

/// Ставит локальное видео на паузу при сворачивании окна (музыка и совместный просмотр не трогаются).
pub(crate) fn pause_video_if_playing(ui: &MainWindow, st: &AppState) {
    if !ui.get_has_video() || ui.get_is_audio_mode() || ui.get_is_stopped() || !ui.get_is_playing()
    {
        return;
    }
    if is_party_sync_active(ui, st) {
        return;
    }
    do_toggle_play(ui, st);
}

pub(super) fn bind_window_and_nav_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let last_top = st.last_top_activity.clone();
        ui.on_top_bar_activity(move || {
            last_top.set(Instant::now());
            if let Some(ui) = ui_weak.upgrade() {
                if !ui.get_top_osd_visible() {
                    ui.set_top_osd_visible(true);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let last_dock = st.last_dock_activity.clone();
        ui.on_dock_bar_activity(move || {
            last_dock.set(Instant::now());
            if let Some(ui) = ui_weak.upgrade() {
                if !ui.get_dock_osd_visible() {
                    ui.set_dock_osd_visible(true);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_nav_selected(move |idx| {
            let now = Instant::now();
            st.last_top_activity.set(now);
            st.last_dock_activity.set(now);
            let Some(ui) = ui_weak.upgrade() else { return };
            super::search::close_omnibox(&ui, &st);
            ui.set_active_nav(idx);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_language_changed(move |lang| {
            let normalized = if lang.as_str().eq_ignore_ascii_case("en") {
                "en"
            } else {
                "ru"
            };
            let en = normalized == "en";
            *st.config_language.borrow_mut() = normalized.to_string();
            st.party_store.set_english(en);
            crate::sync_skins_and_accents_ui(&st);
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<Tr>().set_lang(normalized.into());
                if let Some(pl) = st.playlist_win.borrow().as_ref().and_then(|w| w.upgrade()) {
                    sync_playlist_window_theme(&ui, &pl);
                }
                if let Some(ctrl) = st.control_win.borrow().as_ref().and_then(|w| w.upgrade()) {
                    crate::skins::sync_theme_to_control(&ui, &ctrl);
                }
                super::popups::sync_popup_windows_theme(&ui, &st);
                super::search::sync_omnibox_pill(&ui, &st);
                sync_turn_ui(&ui, &st, None);
                sync_all_ui(&ui, &st);
                super::control_panel::sync_autoeq_catalog_status_lang(&ui, &st);
                ui.set_status_text(if en {
                    "Language: English".into()
                } else {
                    "Язык: Русский".into()
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_start_window_drag(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if !ui.window().is_fullscreen() {
                    let _ = crate::win_drop::begin_main_window_drag();
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let win = ui.window();
                if win.is_fullscreen() {
                    win.set_fullscreen(false);
                    ui.set_is_fullscreen(false);
                }
                win.set_minimized(true);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_maximize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let win = ui.window();
                if win.is_fullscreen() {
                    win.set_fullscreen(false);
                    ui.set_is_fullscreen(false);
                    crate::win_drop::ensure_main_window_frame();
                    return;
                }
                let next = !win.is_maximized();
                win.set_maximized(next);
                ui.set_is_maximized(next);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_close_window(move || {
            let Some(ui) = ui_weak.upgrade() else {
                let _ = slint::quit_event_loop();
                return;
            };
            if st.desktop_settings.borrow().minimize_to_tray {
                crate::hide_main_to_tray(&ui, &st);
            } else {
                crate::quit_app(&ui);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_toggle_fullscreen(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_toggle_fullscreen(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_toggle_mini(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let win = ui.window();
            let now = Instant::now();
            st.last_top_activity.set(now);
            st.last_dock_activity.set(now);
            ui.set_top_osd_visible(true);
            ui.set_dock_osd_visible(true);

            if !ui.get_is_mini() {
                if win.is_fullscreen() {
                    win.set_fullscreen(false);
                    ui.set_is_fullscreen(false);
                }
                if win.is_maximized() {
                    win.set_maximized(false);
                    ui.set_is_maximized(false);
                }
                *st.saved_win_state.borrow_mut() = Some(SavedWindowState {
                    size: win.size(),
                    pos: win.position(),
                    was_pinned: ui.get_is_pinned(),
                });

                super::search::close_omnibox(&ui, &st);
                ui.set_right_drawer_open(false);
                ui.set_room_card_open(false);
                ui.set_signal_path_open(false);
                ui.set_is_mini(true);
                ui.set_is_pinned(true);
                let _ = crate::win_drop::set_window_topmost_by_title("OPVS", true);

                let scale = win.scale_factor();
                win.set_size(PhysicalSize::new(
                    (480.0 * scale).round() as u32,
                    (270.0 * scale).round() as u32,
                ));
                ui.set_status_text(
                    tr(en, "Mini-player (I to restore)", "Мини-плеер (I — вернуть)").into(),
                );
            } else {
                ui.set_is_mini(false);
                if let Some(prev) = st.saved_win_state.borrow_mut().take() {
                    ui.set_is_pinned(prev.was_pinned);
                    let _ = crate::win_drop::set_window_topmost_by_title("OPVS", prev.was_pinned);
                    win.set_size(prev.size);
                    win.set_position(prev.pos);
                }
                ui.set_status_text(tr(en, "Normal mode", "Обычный режим").into());
            }
        });
    }
}

pub(super) fn bind_playback_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_open_file(move || {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let filter_name = tr(
                    is_en(&st),
                    "Media (Video, Audio, CUE)",
                    "Медиа (Видео, Аудио, CUE)",
                );
                let picked = rfd::FileDialog::new()
                    .add_filter(filter_name, MEDIA_EXTS)
                    .pick_file();
                if let (Some(path), Some(ui)) = (picked, ui_weak.upgrade()) {
                    open_media_path(&path, &ui, &st);
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_toggle_play(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_toggle_play(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_play_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_play_clicked(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_pause_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_pause_clicked(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_stop_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_stop_clicked(&ui, &st);
            }
        });
    }
    {
        let st = st.clone();
        ui.on_step_press(move |dir| {
            let mut hold = st.step_hold.borrow_mut();
            hold.dir = dir;
            hold.pressed_at = Some(Instant::now());
            hold.last_seek_at = None;
            hold.did_seek = false;
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_step_release(move |dir, inside| {
            let did_seek = {
                let mut hold = st.step_hold.borrow_mut();
                let was_seeking = hold.did_seek;
                *hold = StepHoldState::default();
                was_seeking
            };
            if did_seek || !inside {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                if dir < 0 {
                    do_step_prev(&ui, &st);
                } else if dir > 0 {
                    do_step_next(&ui, &st);
                }
            }
        });
    }
    {
        let st = st.clone();
        ui.on_step_cancel(move || {
            *st.step_hold.borrow_mut() = StepHoldState::default();
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_video_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !ui.get_has_video() || ui.get_is_audio_mode() {
                return;
            }
            let seq = st.click_seq.get().wrapping_add(1);
            st.click_seq.set(seq);

            let ui_weak = ui_weak.clone();
            let st = st.clone();
            Timer::single_shot(Duration::from_millis(210), move || {
                if st.click_seq.get() == seq {
                    if let Some(ui) = ui_weak.upgrade() {
                        if ui.get_has_video()
                            && !ui.get_is_audio_mode()
                            && !ui.get_web_active()
                            && ui.get_active_nav() == 0
                        {
                            do_toggle_play(&ui, &st);
                        }
                    }
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_video_double_clicked(move || {
            st.click_seq.set(st.click_seq.get().wrapping_add(1));
            if let Some(ui) = ui_weak.upgrade() {
                if !ui.get_is_audio_mode() {
                    do_toggle_fullscreen(&ui, &st);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_cycle_repeat(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let next = (ui.get_repeat_mode() + 1) % 3; // 0=Off, 1=One, 2=All
            let loop_one = next == 1;
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_loop_file(loop_one)
            {
                Ok(_) => {
                    ui.set_repeat_mode(next);
                    let status = match next {
                        1 => tr(en, "Repeat: Track", "Повтор: Один файл"),
                        2 => tr(en, "Repeat: Playlist", "Повтор: Плейлист"),
                        _ => tr(en, "Repeat: Off", "Повтор: Выкл"),
                    };
                    ui.set_status_text(status.into());
                }
                Err(err) => error!("loop-file error: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let lang = st.config_language.clone();
        ui.on_toggle_shuffle(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let en = lang.borrow().eq_ignore_ascii_case("en");
                let next = !ui.get_shuffle_enabled();
                ui.set_shuffle_enabled(next);
                ui.set_status_text(if next {
                    tr(en, "Queue shuffle: On", "Случайный порядок очереди: Вкл").into()
                } else {
                    tr(en, "Queue shuffle: Off", "Случайный порядок очереди: Выкл").into()
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let lang = st.config_language.clone();
        ui.on_toggle_favorite(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let en = lang.borrow().eq_ignore_ascii_case("en");
                let next = !ui.get_favorite_active();
                ui.set_favorite_active(next);
                ui.set_status_text(if next {
                    tr(en, "Added to Favorites", "Добавлено в Избранное").into()
                } else {
                    tr(en, "Removed from Favorites", "Убрано из Избранного").into()
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_seek_to(move |seconds| {
            if let Some(ui) = ui_weak.upgrade() {
                do_seek_absolute(&ui, &st, seconds as f64, "seek_absolute");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_seek_relative(move |delta| {
            if let Some(ui) = ui_weak.upgrade() {
                do_seek_relative(&ui, &st, delta as f64, "seek_relative");
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_timeline_preview_request(move |sec| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !sec.is_finite()
                || !ui.get_has_video()
                || ui.get_is_audio_mode()
                || ui.get_is_stopped()
                || ui.get_is_mini()
            {
                return;
            }
            let dur = ui.get_duration() as f64;
            if !dur.is_finite() || dur <= 0.2 {
                return;
            }
            let cur = st.current_path.borrow().clone();
            if cur.is_empty() {
                return;
            }
            let path = PathBuf::from(&cur);
            if !path.is_file() {
                return;
            }
            if let Some(frame) = st
                .scrub_preview
                .borrow_mut()
                .request(&path, sec as f64, dur)
            {
                if let Some(img) =
                    crate::audio_bridge::rgba_to_slint_image(&frame.rgba, frame.width, frame.height)
                {
                    ui.set_scrub_preview_frame(img);
                    ui.set_has_scrub_preview(true);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_step_speed(move |delta| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !delta.is_finite() || !ui.get_has_video() || ui.get_is_stopped() {
                return;
            }
            let en = is_en(&st);
            let party_sync = is_party_sync_active(&ui, &st);
            if party_sync && is_guest_locked(&st.party_store) {
                ui.set_status_text(
                    tr(
                        en,
                        "Speed control locked by host",
                        "Управление скоростью заблокировано хостом",
                    )
                    .into(),
                );
                return;
            }
            let raw_cur = ui.global::<ControlState>().get_playback_speed();
            let cur = if raw_cur.is_finite() { raw_cur } else { 1.0 };
            let target = if delta.abs() < 0.001 {
                1.0
            } else {
                (((cur + delta) * 10.0).round() / 10.0).clamp(0.25, 4.0)
            };
            if st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_speed(target as f64)
                .is_ok()
            {
                sync_speed_across_windows(&ui, &st, target);
                if party_sync {
                    broadcast_sync(
                        &st,
                        SyncCommand::Rate {
                            rate: target as f64,
                            seq: 0,
                        },
                    );
                }
                let msg = if en {
                    format!("Speed: {target:.2}x")
                } else {
                    format!("Скорость: {target:.2}x")
                };
                ui.set_status_text(msg.into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_frame_step(move |forward| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !ui.get_has_video() || ui.get_is_audio_mode() || ui.get_is_stopped() {
                return;
            }
            let en = is_en(&st);
            if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
                ui.set_status_text(
                    tr(
                        en,
                        "Host controls P2P stream seeking",
                        "Перемоткой P2P-стрима управляет хост",
                    )
                    .into(),
                );
                return;
            }
            if is_party_sync_active(&ui, &st) && is_guest_locked(&st.party_store) {
                ui.set_status_text(
                    tr(
                        en,
                        "Controls locked by host",
                        "Управление заблокировано хостом",
                    )
                    .into(),
                );
                return;
            }
            if st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .frame_step(forward)
                .is_ok()
            {
                ui.set_is_playing(false);
                sync_playlist_playing(&ui, &st, false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_set_volume(move |vol| {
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
            st.user_volume.set(clamped);
            let effective = (clamped * st.ducking_mult.get()) as f64;
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_volume(effective)
            {
                Ok(_) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_volume_across_windows(&ui, &st, clamped);
                    }
                }
                Err(err) => error!("set_volume error: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_toggle_mute(move || {
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .toggle_mute()
            {
                Ok(muted) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_muted(muted);
                        sync_playlist_audio(&ui, &st, ui.get_volume(), muted);
                    }
                }
                Err(err) => error!("toggle_mute error: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_select_audio_track(move |id| {
            let en = is_en(&st);
            let track_id = id as i64;
            if st.stream_mesh.role() == MeshRole::Guest && st.stream_mesh.is_active() {
                let multi_action = {
                    let mut sess = st.guest_stream_session.borrow_mut();
                    if sess.multi_audio {
                        if let Err(err) = st.stream_mesh.request_audio_track(track_id) {
                            warn!("Failed to request remote audio track: {err}");
                            return;
                        }
                        sess.selected_track_id = track_id;
                        sess.reload_gen = sess.reload_gen.wrapping_add(1);
                        let fresh_url = sess
                            .audio_url
                            .as_ref()
                            .map(|base| format!("{base}?t={track_id}&g={}", sess.reload_gen));
                        let label = sess
                            .tracks
                            .iter()
                            .find(|t| t.id == track_id)
                            .map(|t| t.label.clone())
                            .unwrap_or_else(|| {
                                if en {
                                    format!("Track #{track_id}")
                                } else {
                                    format!("Дорожка #{track_id}")
                                }
                            });
                        let items: Vec<TrackItem> = sess
                            .tracks
                            .iter()
                            .map(|t| TrackItem {
                                id: t.id as i32,
                                label: t.label.clone().into(),
                                selected: t.id == track_id,
                            })
                            .collect::<Vec<_>>();
                        Some((fresh_url, label, items))
                    } else {
                        None
                    }
                };
                if let Some((fresh_url, label, items)) = multi_action {
                    if let Some(url) = fresh_url {
                        if let Err(err) = st
                            .player
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .replace_external_audio(&url)
                        {
                            warn!("Failed to reconnect P2P audio stream: {err}");
                        }
                    }
                    st.audio_model.set_vec(items);
                    if let Some(ui) = ui_weak.upgrade() {
                        let msg = if en {
                            format!("P2P audio: {label}")
                        } else {
                            format!("P2P озвучка: {label}")
                        };
                        ui.set_status_text(msg.into());
                    }
                    return;
                }
            }
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .select_audio_track(track_id)
            {
                Ok(()) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        let msg = if en {
                            format!("Audio track #{id}")
                        } else {
                            format!("Аудиодорожка #{id}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => error!("Failed to switch audio track: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_select_sub_track(move |id| {
            let en = is_en(&st);
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .select_sub_track(id as i64)
            {
                Ok(()) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        let msg = if id <= 0 {
                            tr(en, "Subtitles off", "Субтитры выключены").to_string()
                        } else if en {
                            format!("Subtitles #{id}")
                        } else {
                            format!("Субтитры #{id}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => error!("Failed to switch subtitle track: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_jump_to_chapter(move |idx| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if !ui.get_has_video() {
                return;
            }
            if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
                ui.set_status_text(
                    tr(
                        en,
                        "Host controls P2P stream seeking",
                        "Перемоткой P2P-стрима управляет хост",
                    )
                    .into(),
                );
                return;
            }
            let party_sync = is_party_sync_active(&ui, &st);
            if party_sync && is_guest_locked(&st.party_store) {
                ui.set_status_text(
                    tr(
                        en,
                        "Controls locked by host",
                        "Управление заблокировано хостом",
                    )
                    .into(),
                );
                return;
            }
            let res = {
                let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
                p.jump_to_chapter(idx as i64).map(|_| p.metrics().position)
            };
            match res {
                Ok(pos) => {
                    ui.set_position(pos as f32);
                    ui.set_pos_text(format_time(pos).into());
                    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                        let _ = st.stream_mesh.host_seek(pos);
                    }
                    if party_sync {
                        broadcast_sync(
                            &st,
                            SyncCommand::Seek {
                                position: pos,
                                seq: 0,
                            },
                        );
                    }
                    let msg = if en {
                        format!("Chapter #{}", idx + 1)
                    } else {
                        format!("Глава #{}", idx + 1)
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => error!("Failed to jump to chapter: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_skip_opening(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if !ui.get_has_video() {
                return;
            }
            if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
                ui.set_status_text(
                    tr(
                        en,
                        "Host controls P2P stream seeking",
                        "Перемоткой P2P-стрима управляет хост",
                    )
                    .into(),
                );
                return;
            }
            let party_sync = is_party_sync_active(&ui, &st);
            if party_sync && is_guest_locked(&st.party_store) {
                ui.set_status_text(
                    tr(
                        en,
                        "Controls locked by host",
                        "Управление заблокировано хостом",
                    )
                    .into(),
                );
                return;
            }
            let res = {
                let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
                p.skip_opening()
            };
            match res {
                Ok((msg, pos)) => {
                    ui.set_position(pos as f32);
                    ui.set_pos_text(format_time(pos).into());
                    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                        let _ = st.stream_mesh.host_seek(pos);
                    }
                    if party_sync {
                        broadcast_sync(
                            &st,
                            SyncCommand::Seek {
                                position: pos,
                                seq: 0,
                            },
                        );
                    }
                    ui.set_status_text(msg.into());
                }
                Err(err) => error!("Failed to skip opening: {err}"),
            }
        });
    }
}

pub(super) fn bind_library_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_add_to_queue(move || {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let en = is_en(&st);
                let filter_name = tr(en, "Media (Video, Audio, CUE)", "Медиа (Видео, Аудио, CUE)");
                if let Some(files) = rfd::FileDialog::new()
                    .add_filter(filter_name, MEDIA_EXTS)
                    .pick_files()
                {
                    let count = files.len();
                    st.library_store.add_to_queue(&files);
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_library_ui(&ui, &st);
                        let msg = if en {
                            format!("Added to queue: {count}")
                        } else {
                            format!("Добавлено в очередь: {count}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_open_folder(move || {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let Some(dir) = rfd::FileDialog::new().pick_folder() else {
                    return;
                };
                if let Some(ui) = ui_weak.upgrade() {
                    open_folder_as_playlist(&dir, &ui, &st);
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_play_library_item(move |path_str| {
            if let Some(ui) = ui_weak.upgrade() {
                let path = PathBuf::from(path_str.as_str());
                if !path.exists() {
                    let en = is_en(&st);
                    ui.set_status_text(
                        tr(en, "File not found on disk", "Файл не найден на диске").into(),
                    );
                    return;
                }
                open_media_path(&path, &ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_remove_queue_item(move |idx| {
            if idx >= 0 {
                st.library_store.remove_from_queue(idx as usize);
                if let Some(ui) = ui_weak.upgrade() {
                    sync_library_ui(&ui, &st);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_clear_queue(move || {
            st.playlist_title.borrow_mut().clear();
            st.library_store.clear_queue();
            if let Some(ui) = ui_weak.upgrade() {
                sync_library_ui(&ui, &st);
                let en = is_en(&st);
                ui.set_status_text(tr(en, "Queue cleared", "Очередь очищена").into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_clear_history(move || {
            st.library_store.clear_history();
            if let Some(ui) = ui_weak.upgrade() {
                sync_library_ui(&ui, &st);
                let en = is_en(&st);
                ui.set_status_text(tr(en, "History cleared", "История очищена").into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_filter_selected(move |f| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_library_filter(f);
                ui.set_library_selected_folder("".into());
                sync_library_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_toggle_video_tree(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let next = !ui.get_library_video_tree_expanded();
            ui.set_library_video_tree_expanded(next);
            if next && st.video_expanded_folders.borrow().is_empty() {
                let empty = HashSet::new();
                let roots = st.library_store.indexer().folder_tree(false, &empty);
                if roots.len() == 1 && roots[0].has_children {
                    st.video_expanded_folders
                        .borrow_mut()
                        .insert(roots[0].key.clone());
                }
            }
            sync_folder_trees_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_toggle_audio_tree(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let next = !ui.get_library_audio_tree_expanded();
            ui.set_library_audio_tree_expanded(next);
            if next && st.audio_expanded_folders.borrow().is_empty() {
                let empty = HashSet::new();
                let roots = st.library_store.indexer().folder_tree(true, &empty);
                if roots.len() == 1 && roots[0].has_children {
                    st.audio_expanded_folders
                        .borrow_mut()
                        .insert(roots[0].key.clone());
                }
            }
            sync_folder_trees_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_toggle_folder_expand(move |filter, key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key_str = key.to_string();
            let set = if filter == 4 {
                &st.audio_expanded_folders
            } else {
                &st.video_expanded_folders
            };
            {
                let mut guard = set.borrow_mut();
                if !guard.remove(&key_str) {
                    guard.insert(key_str);
                }
            }
            sync_folder_trees_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_select_folder(move |filter, key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_library_filter(filter);
            ui.set_library_selected_folder(key);
            sync_library_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_library_search_changed(move |_| {
            if let Some(ui) = ui_weak.upgrade() {
                sync_library_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_play_random_from_library(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (_, queue, history) = st.library_store.snapshot();
            let from_queue = !queue.is_empty();
            let pool: Vec<String> = if from_queue {
                queue.into_iter().map(|e| e.path).collect()
            } else {
                history.into_iter().map(|e| e.path).collect()
            };
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(0);
            let pick = if !pool.is_empty() {
                Some((pool[seed % pool.len()].clone(), from_queue))
            } else {
                st.library_store
                    .indexer()
                    .random_path(seed)
                    .map(|p| (p, false))
            };
            if let Some((path, keep_pl)) = pick {
                if keep_pl {
                    open_media_path_keep_playlist(Path::new(&path), &ui, &st);
                } else {
                    open_media_path(Path::new(&path), &ui, &st);
                }
            } else {
                let en = is_en(&st);
                ui.set_status_text(
                    tr(
                        en,
                        "Add files or folders to the library",
                        "Добавь файлы или папки в библиотеку",
                    )
                    .into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_index_add_folder(move || {
            let ui_weak = ui_weak.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let Some(dir) = rfd::FileDialog::new().pick_folder() else {
                    return;
                };
                let clean = mod_library::indexer::clean_path_string(&dir);
                let key = mod_library::indexer::path_key(&clean);
                let mut folders = st.library_store.indexed_folders();
                if !folders
                    .iter()
                    .any(|existing| mod_library::indexer::path_key(existing) == key)
                {
                    folders.push(clean.clone());
                    st.library_store.set_indexed_folders(&folders);
                    persist_app_config_now(&st);
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_indexer_ui(&ui, &st);
                        let msg = if is_en(&st) {
                            format!("Indexing folder: {clean}")
                        } else {
                            format!("Индексация папки: {clean}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_index_remove_folder(move |idx| {
            if idx < 0 {
                return;
            }
            let mut folders = st.library_store.indexed_folders();
            let pos = idx as usize;
            if pos >= folders.len() {
                return;
            }
            folders.remove(pos);
            st.library_store.set_indexed_folders(&folders);
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_library_selected_folder("".into());
                sync_indexer_ui(&ui, &st);
                sync_library_ui(&ui, &st);
                let en = is_en(&st);
                ui.set_status_text(
                    tr(en, "Folder removed from index", "Папка убрана из индекса").into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_index_rescan(move || {
            st.library_store.rescan_index();
            if let Some(ui) = ui_weak.upgrade() {
                sync_indexer_ui(&ui, &st);
                let en = is_en(&st);
                ui.set_status_text(
                    tr(
                        en,
                        "Rescanning library folders...",
                        "Пересканирование папок библиотеки...",
                    )
                    .into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_play_prev_in_queue(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_step_prev(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_play_next_in_queue(move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_step_next(&ui, &st);
            }
        });
    }
}
