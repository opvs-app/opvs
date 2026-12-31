use std::time::{Duration, Instant};

use opvs_core::{HotkeyAction, KeyCombo};
use opvs_ui::{HotkeyItem, MainWindow};
use slint::ComponentHandle;

use super::ui_sync::persist_app_config_now;
use crate::win_drop::{self, HotkeyCaptureResult, MediaCommand, SmtcPlaybackStatus, SmtcSnapshot};
use crate::AppState;

const MEDIA_CMD_DEDUP_MS: u64 = 150;

/// Состояние режима записи нового бинда в Настройках.
#[derive(Default)]
pub(crate) struct HotkeyRuntimeState {
    pub(crate) recording_action: Option<HotkeyAction>,
}

/// Потокобезопасный дедупликатор аппаратных медиа-команд (`WM_APPCOMMAND` + SMTC).
#[derive(Default)]
pub(crate) struct MediaCommandDedup {
    last_media_cmd: Option<(MediaCommand, Instant)>,
}

impl MediaCommandDedup {
    pub(crate) fn should_accept(&mut self, cmd: MediaCommand, now: Instant) -> bool {
        let same_group = |a: MediaCommand, b: MediaCommand| -> bool {
            a == b
                || matches!(
                    (a, b),
                    (
                        MediaCommand::PlayPause | MediaCommand::Play | MediaCommand::Pause,
                        MediaCommand::PlayPause | MediaCommand::Play | MediaCommand::Pause
                    )
                )
        };
        if let Some((prev, at)) = self.last_media_cmd {
            if now.saturating_duration_since(at) < Duration::from_millis(MEDIA_CMD_DEDUP_MS)
                && same_group(prev, cmd)
            {
                return false;
            }
        }
        self.last_media_cmd = Some((cmd, now));
        true
    }
}

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

pub(crate) fn sync_hotkeys_ui(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let km = st.keymap.borrow();
    let recording = st.hotkey_runtime.borrow().recording_action;
    let items: Vec<HotkeyItem> = HotkeyAction::ALL
        .iter()
        .map(|&action| {
            let combo = km.get(action);
            HotkeyItem {
                id: action.id().into(),
                label: action.label(en).into(),
                keys: combo
                    .map(KeyCombo::display_label)
                    .unwrap_or_default()
                    .into(),
                has_binding: combo.is_some(),
                recording: recording == Some(action),
            }
        })
        .collect::<Vec<_>>();
    st.hotkeys_model.set_vec(items);
    ui.set_hotkeys_is_default(km.is_default());
}

pub(crate) fn cancel_hotkey_capture(ui: &MainWindow, st: &AppState) {
    let had = st
        .hotkey_runtime
        .borrow_mut()
        .recording_action
        .take()
        .is_some();
    win_drop::set_hotkey_capture_active(false);
    if had {
        sync_hotkeys_ui(ui, st);
    }
}

pub(crate) fn handle_hotkey_captured(ui: &MainWindow, st: &AppState, res: HotkeyCaptureResult) {
    let target = st.hotkey_runtime.borrow_mut().recording_action.take();
    win_drop::set_hotkey_capture_active(false);
    let Some(action) = target else {
        return;
    };
    let en = is_en(st);

    match res {
        HotkeyCaptureResult::Cancelled => {
            sync_hotkeys_ui(ui, st);
            ui.set_status_text(
                if en {
                    "Key binding cancelled"
                } else {
                    "Назначение клавиши отменено"
                }
                .into(),
            );
        }
        HotkeyCaptureResult::Captured(combo) => {
            let bind_res = {
                let mut km = st.keymap.borrow_mut();
                let res = km.bind(action, combo);
                if res.is_ok() {
                    win_drop::set_keymap(km.clone());
                }
                res
            };
            match bind_res {
                Ok(displaced) => {
                    persist_app_config_now(st);
                    sync_hotkeys_ui(ui, st);
                    let key_lbl = combo.display_label();
                    let act_lbl = action.label(en);
                    let msg = match (en, displaced) {
                        (true, Some(old)) => {
                            format!("{act_lbl}: {key_lbl} (cleared from {})", old.label(true))
                        }
                        (false, Some(old)) => {
                            format!("{act_lbl}: {key_lbl} (снято с «{}»)", old.label(false))
                        }
                        (true, None) => format!("{act_lbl}: {key_lbl}"),
                        (false, None) => format!("{act_lbl}: {key_lbl}"),
                    };
                    ui.set_status_text(msg.into());
                }
                Err(_) => {
                    sync_hotkeys_ui(ui, st);
                }
            }
        }
    }
}

pub(crate) fn dispatch_hotkey_action(ui: &MainWindow, action: HotkeyAction) {
    match action {
        HotkeyAction::PlayPause => {
            ui.invoke_dock_bar_activity();
            ui.invoke_toggle_play();
        }
        HotkeyAction::Stop => {
            ui.invoke_dock_bar_activity();
            ui.invoke_stop_clicked();
        }
        HotkeyAction::SeekBackShort => {
            ui.invoke_dock_bar_activity();
            ui.invoke_seek_relative(-5.0);
        }
        HotkeyAction::SeekForwardShort => {
            ui.invoke_dock_bar_activity();
            ui.invoke_seek_relative(5.0);
        }
        HotkeyAction::SeekBackLong => {
            ui.invoke_dock_bar_activity();
            ui.invoke_seek_relative(-30.0);
        }
        HotkeyAction::SeekForwardLong => {
            ui.invoke_dock_bar_activity();
            ui.invoke_seek_relative(30.0);
        }
        HotkeyAction::VolumeUp => {
            ui.invoke_dock_bar_activity();
            let vmax = ui.get_volume_max().max(50.0);
            ui.invoke_set_volume((ui.get_volume() + 5.0).min(vmax));
        }
        HotkeyAction::VolumeDown => {
            ui.invoke_dock_bar_activity();
            ui.invoke_set_volume((ui.get_volume() - 5.0).max(0.0));
        }
        HotkeyAction::Mute => {
            ui.invoke_dock_bar_activity();
            ui.invoke_toggle_mute();
        }
        HotkeyAction::PrevTrack => {
            ui.invoke_dock_bar_activity();
            ui.invoke_play_prev_in_queue();
        }
        HotkeyAction::NextTrack => {
            ui.invoke_dock_bar_activity();
            ui.invoke_play_next_in_queue();
        }
        HotkeyAction::CycleRepeat => {
            ui.invoke_dock_bar_activity();
            ui.invoke_cycle_repeat();
        }
        HotkeyAction::ToggleShuffle => {
            ui.invoke_dock_bar_activity();
            ui.invoke_toggle_shuffle();
        }
        HotkeyAction::SpeedReset => {
            ui.invoke_dock_bar_activity();
            ui.invoke_step_speed(0.0);
        }
        HotkeyAction::SpeedDown => {
            ui.invoke_dock_bar_activity();
            ui.invoke_step_speed(-0.1);
        }
        HotkeyAction::SpeedUp => {
            ui.invoke_dock_bar_activity();
            ui.invoke_step_speed(0.1);
        }
        HotkeyAction::FramePrev => {
            ui.invoke_dock_bar_activity();
            ui.invoke_frame_step(false);
        }
        HotkeyAction::FrameNext => {
            ui.invoke_dock_bar_activity();
            ui.invoke_frame_step(true);
        }
        HotkeyAction::Fullscreen => {
            ui.invoke_toggle_fullscreen();
        }
        HotkeyAction::SkipOpening => {
            ui.invoke_dock_bar_activity();
            ui.invoke_skip_opening();
        }
        HotkeyAction::TogglePin => {
            ui.set_is_pinned(!ui.get_is_pinned());
        }
        HotkeyAction::ToggleMini => {
            ui.set_cover_lightbox_open(false);
            ui.invoke_toggle_mini();
        }
        HotkeyAction::TogglePlaylist => {
            ui.invoke_dock_bar_activity();
            ui.invoke_toggle_playlist_panel();
        }
        HotkeyAction::ToggleControlPanel => {
            ui.invoke_dock_bar_activity();
            ui.invoke_toggle_control_panel();
        }
        HotkeyAction::ToggleDebug => {
            let next = !ui.get_debug_open();
            ui.set_debug_open(next);
            win_drop::set_debug_open_flag(next);
            ui.window().request_redraw();
        }
        HotkeyAction::OpenFile => {
            ui.invoke_open_file();
        }
    }
}

pub(crate) fn dispatch_media_command(ui: &MainWindow, cmd: MediaCommand) {
    match cmd {
        MediaCommand::PlayPause => {
            ui.invoke_dock_bar_activity();
            ui.invoke_toggle_play();
        }
        MediaCommand::Play => {
            ui.invoke_dock_bar_activity();
            if !ui.get_has_video() || ui.get_is_stopped() || !ui.get_is_playing() {
                ui.invoke_toggle_play();
            }
        }
        MediaCommand::Pause => {
            ui.invoke_dock_bar_activity();
            if ui.get_has_video() && !ui.get_is_stopped() && ui.get_is_playing() {
                ui.invoke_pause_clicked();
            } else if !ui.get_has_video() && ui.get_web_active() {
                ui.invoke_toggle_play();
            }
        }
        MediaCommand::Stop => {
            ui.invoke_dock_bar_activity();
            ui.invoke_stop_clicked();
        }
        MediaCommand::Next => {
            ui.invoke_dock_bar_activity();
            ui.invoke_play_next_in_queue();
        }
        MediaCommand::Previous => {
            ui.invoke_dock_bar_activity();
            ui.invoke_play_prev_in_queue();
        }
    }
}

pub(crate) fn build_smtc_snapshot(ui: &MainWindow) -> SmtcSnapshot {
    if ui.get_has_video() {
        let status = if ui.get_is_stopped() {
            SmtcPlaybackStatus::Stopped
        } else if ui.get_is_playing() {
            SmtcPlaybackStatus::Playing
        } else {
            SmtcPlaybackStatus::Paused
        };
        return SmtcSnapshot {
            status,
            title: ui.get_media_title().to_string(),
            artist: ui.get_audio_artist().to_string(),
            album: ui.get_audio_album().to_string(),
            is_audio: ui.get_is_audio_mode(),
            can_next: true,
            can_prev: true,
        };
    }

    SmtcSnapshot::default()
}

pub(super) fn bind_hotkey_handlers(ui: &MainWindow, st: &AppState) {
    sync_hotkeys_ui(ui, st);

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_hotkey_start_capture(move |id| {
            let Some(action) = HotkeyAction::from_id(id.as_str()) else {
                return;
            };
            let Some(ui) = ui_weak.upgrade() else { return };
            let already = st.hotkey_runtime.borrow().recording_action == Some(action);
            if already {
                cancel_hotkey_capture(&ui, &st);
                return;
            }
            st.hotkey_runtime.borrow_mut().recording_action = Some(action);
            win_drop::set_hotkey_capture_active(true);
            sync_hotkeys_ui(&ui, &st);
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_hotkey_cancel_capture(move || {
            if let Some(ui) = ui_weak.upgrade() {
                cancel_hotkey_capture(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_hotkey_clear(move |id| {
            let Some(action) = HotkeyAction::from_id(id.as_str()) else {
                return;
            };
            {
                let mut km = st.keymap.borrow_mut();
                km.unbind(action);
                win_drop::set_keymap(km.clone());
            }
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                sync_hotkeys_ui(&ui, &st);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_hotkey_reset_defaults(move || {
            st.hotkey_runtime.borrow_mut().recording_action = None;
            win_drop::set_hotkey_capture_active(false);
            {
                let mut km = st.keymap.borrow_mut();
                km.reset_defaults();
                win_drop::set_keymap(km.clone());
            }
            persist_app_config_now(&st);
            if let Some(ui) = ui_weak.upgrade() {
                sync_hotkeys_ui(&ui, &st);
                let en = is_en(&st);
                ui.set_status_text(
                    if en {
                        "Hotkeys reset to defaults"
                    } else {
                        "Горячие клавиши сброшены по умолчанию"
                    }
                    .into(),
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_command_deduplicator_drops_appcommand_smtc_double_fire() {
        let mut dedup = MediaCommandDedup::default();
        let t0 = Instant::now();

        assert!(dedup.should_accept(MediaCommand::PlayPause, t0));
        // Дубль от SMTC через 40 мс режется
        assert!(!dedup.should_accept(MediaCommand::Pause, t0 + Duration::from_millis(40)));
        // Другая команда (Next) проходит сразу
        assert!(dedup.should_accept(MediaCommand::Next, t0 + Duration::from_millis(50)));
        // Повтор Next после окна 150 мс снова проходит
        assert!(dedup.should_accept(MediaCommand::Next, t0 + Duration::from_millis(210)));
    }
}
