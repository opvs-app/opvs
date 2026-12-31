#![cfg(windows)]

use std::ffi::c_void;

use anyhow::{Context, Result};
use tracing::{info, warn};
use windows::core::{factory, HSTRING};
use windows::Foundation::TypedEventHandler;
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;

use crate::win_drop::{MediaCommand, SmtcPlaybackStatus, SmtcSnapshot};

/// Интеграция с Windows System Media Transport Controls (SMTC):
/// даёт работу аппаратных медиа-клавиш в фоне/трее и нативный OSD Windows 10/11.
pub(crate) struct SmtcController {
    controls: SystemMediaTransportControls,
    remove_handler: Option<Box<dyn FnOnce()>>,
    last_snapshot: Option<SmtcSnapshot>,
}

impl SmtcController {
    pub(crate) fn new(
        hwnd_raw: isize,
        on_command: impl Fn(MediaCommand) + Send + Sync + 'static,
    ) -> Result<Self> {
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let interop: ISystemMediaTransportControlsInterop =
            factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()
                .context("RoGetActivationFactory(SystemMediaTransportControls)")?;
        let controls: SystemMediaTransportControls = unsafe {
            interop
                .GetForWindow(hwnd)
                .context("ISystemMediaTransportControlsInterop::GetForWindow")?
        };

        let _ = controls.SetIsEnabled(false);
        let _ = controls.SetIsPlayEnabled(true);
        let _ = controls.SetIsPauseEnabled(true);
        let _ = controls.SetIsStopEnabled(true);
        let _ = controls.SetIsNextEnabled(true);
        let _ = controls.SetIsPreviousEnabled(true);
        let _ = controls.SetPlaybackStatus(MediaPlaybackStatus::Closed);

        let handler = TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_sender, args| {
            if let Some(args) = args.as_ref() {
                if let Ok(button) = args.Button() {
                    let cmd = match button {
                        SystemMediaTransportControlsButton::Play => Some(MediaCommand::Play),
                        SystemMediaTransportControlsButton::Pause => Some(MediaCommand::Pause),
                        SystemMediaTransportControlsButton::Stop => Some(MediaCommand::Stop),
                        SystemMediaTransportControlsButton::Next => Some(MediaCommand::Next),
                        SystemMediaTransportControlsButton::Previous => {
                            Some(MediaCommand::Previous)
                        }
                        _ => None,
                    };
                    if let Some(cmd) = cmd {
                        on_command(cmd);
                    }
                }
            }
            Ok(())
        });

        let token = controls
            .ButtonPressed(&handler)
            .context("SystemMediaTransportControls::ButtonPressed")?;
        let controls_for_drop = controls.clone();
        let remove_handler: Box<dyn FnOnce()> = Box::new(move || {
            let _ = controls_for_drop.RemoveButtonPressed(token);
            let _ = controls_for_drop.SetIsEnabled(false);
        });

        info!("Windows SMTC initialized");
        Ok(Self {
            controls,
            remove_handler: Some(remove_handler),
            last_snapshot: None,
        })
    }

    pub(crate) fn update(&mut self, snap: &SmtcSnapshot) {
        if self.last_snapshot.as_ref() == Some(snap) {
            return;
        }
        match self.apply_snapshot(snap) {
            Ok(()) => {
                self.last_snapshot = Some(snap.clone());
            }
            Err(err) => {
                warn!("Windows SMTC update failed: {err}");
            }
        }
    }

    fn apply_snapshot(&self, snap: &SmtcSnapshot) -> windows::core::Result<()> {
        let active = snap.status != SmtcPlaybackStatus::Closed;
        self.controls.SetIsEnabled(active)?;
        self.controls.SetIsPlayEnabled(active)?;
        self.controls.SetIsPauseEnabled(active)?;
        self.controls.SetIsStopEnabled(active)?;
        self.controls.SetIsNextEnabled(active && snap.can_next)?;
        self.controls
            .SetIsPreviousEnabled(active && snap.can_prev)?;

        let status = match snap.status {
            SmtcPlaybackStatus::Closed => MediaPlaybackStatus::Closed,
            SmtcPlaybackStatus::Stopped => MediaPlaybackStatus::Stopped,
            SmtcPlaybackStatus::Paused => MediaPlaybackStatus::Paused,
            SmtcPlaybackStatus::Playing => MediaPlaybackStatus::Playing,
        };
        self.controls.SetPlaybackStatus(status)?;

        let updater = self.controls.DisplayUpdater()?;
        if !active {
            updater.ClearAll()?;
            updater.Update()?;
            return Ok(());
        }

        let title = if snap.title.trim().is_empty() {
            "OPVS"
        } else {
            snap.title.trim()
        };

        if snap.is_audio {
            updater.SetType(MediaPlaybackType::Music)?;
            let props = updater.MusicProperties()?;
            props.SetTitle(&HSTRING::from(title))?;
            props.SetArtist(&HSTRING::from(snap.artist.trim()))?;
            props.SetAlbumTitle(&HSTRING::from(snap.album.trim()))?;
        } else {
            updater.SetType(MediaPlaybackType::Video)?;
            let props = updater.VideoProperties()?;
            props.SetTitle(&HSTRING::from(title))?;
            props.SetSubtitle(&HSTRING::from(snap.artist.trim()))?;
        }

        updater.Update()?;
        Ok(())
    }
}

impl Drop for SmtcController {
    fn drop(&mut self) {
        if let Some(cleanup) = self.remove_handler.take() {
            cleanup();
        }
    }
}
