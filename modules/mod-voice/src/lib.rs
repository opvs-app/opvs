pub mod audio_io;
pub mod codec;
pub mod dsp;
pub mod mesh;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use opvs_core::{EventBus, ModuleMeta, OpvsModule};
use tracing::info;

pub use audio_io::{
    list_audio_devices, AudioDevices, AudioEngineHandle, AudioShared, CapturedVoiceFrame,
};
pub use dsp::{
    step_ducking_multiplier, DspConfig, FrameMetrics, VoiceDsp, VOICE_FRAME_SIZE, VOICE_SAMPLE_RATE,
};
pub use mesh::{OutgoingVoiceSignal, VoiceMesh};

#[derive(Debug, Clone)]
pub struct VoiceSnapshot {
    pub enabled: bool,
    pub active: bool,
    pub loopback: bool,
    pub muted: bool,
    pub deafened: bool,
    pub speaking: bool,
    pub remote_speaking: bool,
    pub mic_level: f32,
    pub dsp: DspConfig,
    pub devices: AudioDevices,
    pub selected_input: String,
    pub selected_output: String,
}

impl VoiceSnapshot {
    pub fn active_input_label(&self) -> &str {
        if !self.selected_input.is_empty() {
            &self.selected_input
        } else {
            &self.devices.default_input
        }
    }

    pub fn active_output_label(&self) -> &str {
        if !self.selected_output.is_empty() {
            &self.selected_output
        } else {
            &self.devices.default_output
        }
    }
}

struct VoiceInner {
    enabled: bool,
    devices: AudioDevices,
    selected_input: String,
    selected_output: String,
    engine: Option<AudioEngineHandle>,
}

/// Потокобезопасное хранилище состояния войса, DSP-настроек и WASAPI-потока.
#[derive(Clone)]
pub struct VoiceStore {
    inner: Arc<Mutex<VoiceInner>>,
    shared: Arc<AudioShared>,
}

impl Default for VoiceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VoiceInner {
                enabled: false,
                devices: AudioDevices::default(),
                selected_input: String::new(),
                selected_output: String::new(),
                engine: None,
            })),
            shared: Arc::new(AudioShared::default()),
        }
    }

    pub fn set_active(&self, enabled: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.enabled = enabled;
        if enabled {
            inner.devices = list_audio_devices();
        } else {
            if let Some(mut eng) = inner.engine.take() {
                eng.stop();
            }
            self.shared.loopback.store(false, Ordering::Relaxed);
            self.shared.speaking.store(false, Ordering::Relaxed);
            self.shared
                .mic_level_bits
                .store(0.0f32.to_bits(), Ordering::Relaxed);
            self.shared.clear_all_playback();
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap().enabled
    }

    pub fn refresh_devices(&self) -> AudioDevices {
        let devs = list_audio_devices();
        let mut inner = self.inner.lock().unwrap();
        inner.devices = devs.clone();
        devs
    }

    /// Восстанавливает сохранённые устройства из конфига (`""` = системное по умолчанию).
    pub fn set_saved_devices(&self, input: String, output: String) {
        let mut inner = self.inner.lock().unwrap();
        inner.selected_input = input.trim().to_string();
        inner.selected_output = output.trim().to_string();
    }

    /// Переключает микрофон (`""` = системный по умолчанию). При активном войсе делает горячий рестарт.
    pub fn set_input_device(&self, name: String) -> Result<bool> {
        let clean = name.trim().to_string();
        let mut inner = self.inner.lock().unwrap();
        if inner.selected_input == clean {
            return Ok(false);
        }
        let prev = std::mem::replace(&mut inner.selected_input, clean);
        if let Err(err) = Self::restart_engine_if_active(&mut inner, &self.shared) {
            inner.selected_input = prev;
            if Self::start_engine_locked(&mut inner, &self.shared).is_err() {
                self.shared.loopback.store(false, Ordering::Relaxed);
            }
            return Err(err);
        }
        Ok(true)
    }

    /// Переключает устройство вывода (`""` = системное по умолчанию). При активном войсе делает горячий рестарт.
    pub fn set_output_device(&self, name: String) -> Result<bool> {
        let clean = name.trim().to_string();
        let mut inner = self.inner.lock().unwrap();
        if inner.selected_output == clean {
            return Ok(false);
        }
        let prev = std::mem::replace(&mut inner.selected_output, clean);
        if let Err(err) = Self::restart_engine_if_active(&mut inner, &self.shared) {
            inner.selected_output = prev;
            if Self::start_engine_locked(&mut inner, &self.shared).is_err() {
                self.shared.loopback.store(false, Ordering::Relaxed);
            }
            return Err(err);
        }
        Ok(true)
    }

    fn start_engine_locked(inner: &mut VoiceInner, shared: &Arc<AudioShared>) -> Result<()> {
        let in_name = if inner.selected_input.is_empty() {
            None
        } else {
            Some(inner.selected_input.clone())
        };
        let out_name = if inner.selected_output.is_empty() {
            None
        } else {
            Some(inner.selected_output.clone())
        };
        let eng = AudioEngineHandle::start(in_name, out_name, Arc::clone(shared))?;
        inner.engine = Some(eng);
        Ok(())
    }

    fn restart_engine_if_active(inner: &mut VoiceInner, shared: &Arc<AudioShared>) -> Result<()> {
        let Some(mut old) = inner.engine.take() else {
            return Ok(());
        };
        old.stop();
        shared.speaking.store(false, Ordering::Relaxed);
        shared
            .mic_level_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        Self::start_engine_locked(inner, shared)
    }

    /// Запускает WASAPI захват + вывод (для войса в комнате или локального Loopback-теста).
    pub fn start_audio(&self, loopback: bool) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.enabled {
            bail!("Модуль mod-voice выключен");
        }
        self.shared.loopback.store(loopback, Ordering::Relaxed);
        if inner.engine.is_some() {
            return Ok(());
        }
        if let Err(err) = Self::start_engine_locked(&mut inner, &self.shared) {
            self.shared.loopback.store(false, Ordering::Relaxed);
            return Err(err);
        }
        Ok(())
    }

    pub fn stop_audio(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(mut eng) = inner.engine.take() {
            eng.stop();
        }
        self.shared.loopback.store(false, Ordering::Relaxed);
        self.shared.speaking.store(false, Ordering::Relaxed);
        self.shared
            .mic_level_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.shared.clear_all_playback();
    }

    pub fn toggle_mute(&self) -> bool {
        let next = !self.shared.muted.load(Ordering::Relaxed);
        self.shared.muted.store(next, Ordering::Relaxed);
        next
    }

    pub fn toggle_deafen(&self) -> bool {
        let next = !self.shared.deafened.load(Ordering::Relaxed);
        self.shared.deafened.store(next, Ordering::Relaxed);
        next
    }

    pub fn update_dsp<F: FnOnce(&mut DspConfig)>(&self, f: F) -> DspConfig {
        let mut cfg = self.shared.dsp_cfg.lock().unwrap();
        f(&mut cfg);
        *cfg
    }

    pub fn shared_audio(&self) -> Arc<AudioShared> {
        Arc::clone(&self.shared)
    }

    pub fn snapshot(&self) -> VoiceSnapshot {
        let inner = self.inner.lock().unwrap();
        let dsp = *self.shared.dsp_cfg.lock().unwrap();
        VoiceSnapshot {
            enabled: inner.enabled,
            active: inner.engine.is_some(),
            loopback: self.shared.loopback.load(Ordering::Relaxed),
            muted: self.shared.muted.load(Ordering::Relaxed),
            deafened: self.shared.deafened.load(Ordering::Relaxed),
            speaking: self.shared.speaking.load(Ordering::Relaxed),
            remote_speaking: self.shared.is_remote_speaking(),
            mic_level: f32::from_bits(self.shared.mic_level_bits.load(Ordering::Relaxed)),
            dsp,
            devices: inner.devices.clone(),
            selected_input: inner.selected_input.clone(),
            selected_output: inner.selected_output.clone(),
        }
    }
}

pub struct VoiceModule {
    store: VoiceStore,
    running: bool,
}

impl VoiceModule {
    pub fn new(store: VoiceStore) -> Self {
        Self {
            store,
            running: false,
        }
    }
}

impl OpvsModule for VoiceModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta {
            id: "mod-voice",
            name: "Войс-чат (DSP + P2P)",
            description: "Нативный WASAPI войс: RNNoise, Noise Gate, Компрессор и Ducking",
        }
    }

    fn start(&mut self, _bus: &EventBus) -> Result<()> {
        self.store.set_active(true);
        self.running = true;
        let snap = self.store.snapshot();
        info!(
            inputs = snap.devices.inputs.len(),
            outputs = snap.devices.outputs.len(),
            "mod-voice: запущен (микрофон в ожидании, DSP готов)"
        );
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.store.set_active(false);
        self.running = false;
        info!("mod-voice: остановлен, аудиопотоки освобождены");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_store_device_selection_and_default_labels() {
        let store = VoiceStore::new();
        {
            let mut inner = store.inner.lock().unwrap();
            inner.devices = AudioDevices {
                inputs: vec!["Mic A".into(), "Mic B".into()],
                outputs: vec!["USB DAC".into(), "Monitor".into()],
                default_input: "Mic A".into(),
                default_output: "USB DAC".into(),
            };
        }

        let snap = store.snapshot();
        assert!(snap.selected_input.is_empty());
        assert_eq!(snap.active_input_label(), "Mic A");
        assert_eq!(snap.active_output_label(), "USB DAC");

        assert!(store.set_input_device(" Mic B ".into()).unwrap());
        assert!(!store.set_input_device("Mic B".into()).unwrap());
        assert!(store.set_output_device("Monitor".into()).unwrap());

        let snap2 = store.snapshot();
        assert_eq!(snap2.selected_input, "Mic B");
        assert_eq!(snap2.active_input_label(), "Mic B");
        assert_eq!(snap2.selected_output, "Monitor");
        assert_eq!(snap2.active_output_label(), "Monitor");

        store.set_saved_devices(String::new(), " USB DAC ".into());
        let snap3 = store.snapshot();
        assert!(snap3.selected_input.is_empty());
        assert_eq!(snap3.active_input_label(), "Mic A");
        assert_eq!(snap3.selected_output, "USB DAC");
    }
}
