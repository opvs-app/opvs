use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use mod_audio::parse_autoeq_txt;
use mod_p2p_stream::{MeshRole, P2pQualityPreset};
use mod_party::SyncCommand;
use opvs_core::config::ControlSpoilers;
use opvs_core::AudioDeviceProfile;
use opvs_player::{has_active_eq_bands, EQ_BAND_COUNT};
use opvs_ui::{
    AudioDeviceItem, AutoEqCatalogItem, AutoEqItem, ControlState, ControlWindow, MainWindow,
    PlaylistState,
};
use slint::{ComponentHandle, ModelRc, PhysicalPosition, PhysicalSize, Timer, VecModel, Weak};
use tracing::warn;

use super::net_handlers::{broadcast_sync, is_guest_locked};
use super::playlist::sync_playlist_audio;
use super::ui_sync::persist_app_config_now;
use crate::audio_bridge::{apply_device_profile_to_player, clean_autoeq_name};
use crate::autoeq_bridge::{self, AutoEqCatalogEvent};
use crate::win_drop::{self, PopupMenuItem, WinRect};
use crate::{format_time, AppState, SUB_EXTS};

const CONTROL_WIN_TITLE: &str = "OPVS Control";
const MAGNET_SNAP_LOGICAL_PX: i32 = 22;
const SLIDER_DISPATCH_MS: u64 = 25;

/// Коалесцирующий троттлер для ползунков видео/субтитров:
/// мгновенно применяет первый тик, ограничивает поток до ~40 Гц при быстром драге
/// и гарантированно досылает финальное значение после отпускания мыши.
struct CoalescedSlot<T: Copy + PartialEq> {
    last_value: Option<T>,
    last_sent: Option<Instant>,
    pending: Option<T>,
    timer_armed: bool,
}

impl<T: Copy + PartialEq> CoalescedSlot<T> {
    fn new() -> Self {
        Self {
            last_value: None,
            last_sent: None,
            pending: None,
            timer_armed: false,
        }
    }

    fn submit(&mut self, value: T, now: Instant) -> (bool, bool) {
        if self.last_value == Some(value) {
            return (false, false);
        }
        self.last_value = Some(value);
        let elapsed_ok = self
            .last_sent
            .map(|t| now.saturating_duration_since(t) >= Duration::from_millis(SLIDER_DISPATCH_MS))
            .unwrap_or(true);
        if elapsed_ok && !self.timer_armed {
            self.last_sent = Some(now);
            self.pending = None;
            (true, false)
        } else {
            self.pending = Some(value);
            if self.timer_armed {
                (false, false)
            } else {
                self.timer_armed = true;
                (false, true)
            }
        }
    }

    fn flush(&mut self, now: Instant) -> Option<T> {
        self.timer_armed = false;
        let next = self.pending.take();
        if next.is_some() {
            self.last_sent = Some(now);
        }
        next
    }

    fn reset(&mut self, value: T, now: Instant) {
        self.last_value = Some(value);
        self.pending = None;
        self.last_sent = Some(now);
    }
}

fn dispatch_coalesced<T, F>(slot: &Rc<RefCell<CoalescedSlot<T>>>, value: T, apply: F)
where
    T: Copy + PartialEq + 'static,
    F: Fn(T) + 'static,
{
    let (send_now, arm_timer) = slot.borrow_mut().submit(value, Instant::now());
    if send_now {
        apply(value);
        return;
    }
    if arm_timer {
        let slot_rc = Rc::clone(slot);
        Timer::single_shot(Duration::from_millis(SLIDER_DISPATCH_MS), move || {
            let next = slot_rc.borrow_mut().flush(Instant::now());
            if let Some(v) = next {
                apply(v);
            }
        });
    }
}

type QuadI32Coalescer = Rc<RefCell<CoalescedSlot<(i32, i32, i32, i32)>>>;

#[derive(Clone)]
struct SliderCoalescers {
    video_eq: QuadI32Coalescer,
    video_zoom: Rc<RefCell<CoalescedSlot<i32>>>,
    sub_style: QuadI32Coalescer,
    sub_appearance: Rc<RefCell<CoalescedSlot<(i32, i32)>>>,
}

impl SliderCoalescers {
    fn new() -> Self {
        Self {
            video_eq: Rc::new(RefCell::new(CoalescedSlot::new())),
            video_zoom: Rc::new(RefCell::new(CoalescedSlot::new())),
            sub_style: Rc::new(RefCell::new(CoalescedSlot::new())),
            sub_appearance: Rc::new(RefCell::new(CoalescedSlot::new())),
        }
    }
}

#[derive(Clone, Copy)]
struct EqRuntimeState {
    bands: [f32; EQ_BAND_COUNT],
    auto_preamp: bool,
    bypass: bool,
    norm: bool,
}

fn is_en(st: &AppState) -> bool {
    st.config_language.borrow().eq_ignore_ascii_case("en")
}

/// 15-полосные пресеты по сетке ISO 2/3 октавы:
/// 25, 40, 63, 100, 160, 250, 400, 630, 1k, 1.6k, 2.5k, 4k, 6.3k, 10k, 16k Hz.
fn eq_preset_values(id: &str) -> [f32; EQ_BAND_COUNT] {
    match id {
        "bass" => [
            5.5, 6.0, 5.0, 3.5, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0, 1.5, 1.5,
        ],
        "vocal" => [
            -2.5, -2.0, -1.5, -0.5, 0.0, 1.0, 2.0, 3.5, 4.5, 4.0, 3.0, 1.5, 0.5, 0.0, -1.0,
        ],
        "rock" => [
            4.5, 4.5, 3.5, 2.5, 1.0, 0.0, -1.0, -1.5, -1.0, 0.0, 1.5, 2.5, 3.5, 4.0, 4.5,
        ],
        "metal" => [
            5.0, 5.5, 4.5, 2.5, 0.5, -1.5, -3.0, -3.5, -2.5, -0.5, 2.0, 3.5, 5.0, 5.5, 4.0,
        ],
        _ => [0.0; EQ_BAND_COUNT],
    }
}

fn get_eq_band_at(cs: &ControlState<'_>, idx: usize) -> f32 {
    match idx {
        0 => cs.get_eq0(),
        1 => cs.get_eq1(),
        2 => cs.get_eq2(),
        3 => cs.get_eq3(),
        4 => cs.get_eq4(),
        5 => cs.get_eq5(),
        6 => cs.get_eq6(),
        7 => cs.get_eq7(),
        8 => cs.get_eq8(),
        9 => cs.get_eq9(),
        10 => cs.get_eq10(),
        11 => cs.get_eq11(),
        12 => cs.get_eq12(),
        13 => cs.get_eq13(),
        14 => cs.get_eq14(),
        _ => 0.0,
    }
}

fn set_eq_band_at(cs: &ControlState<'_>, idx: usize, val: f32) {
    if (get_eq_band_at(cs, idx) - val).abs() <= 0.005 {
        return;
    }
    match idx {
        0 => cs.set_eq0(val),
        1 => cs.set_eq1(val),
        2 => cs.set_eq2(val),
        3 => cs.set_eq3(val),
        4 => cs.set_eq4(val),
        5 => cs.set_eq5(val),
        6 => cs.set_eq6(val),
        7 => cs.set_eq7(val),
        8 => cs.set_eq8(val),
        9 => cs.set_eq9(val),
        10 => cs.set_eq10(val),
        11 => cs.set_eq11(val),
        12 => cs.set_eq12(val),
        13 => cs.set_eq13(val),
        14 => cs.set_eq14(val),
        _ => {}
    }
}

fn sync_eq_sliders(cs: &ControlState<'_>, b: &[f32; EQ_BAND_COUNT]) {
    for (idx, &val) in b.iter().enumerate() {
        set_eq_band_at(cs, idx, val);
    }
}

fn apply_spoilers_to_cs(cs: &ControlState<'_>, sp: &ControlSpoilers) {
    cs.set_sp_audio_main(sp.audio_main);
    cs.set_sp_audio_fx(sp.audio_fx);
    cs.set_sp_audio_eq(sp.audio_eq);
    cs.set_sp_audio_autoeq(sp.audio_autoeq);
    cs.set_sp_audio_device(sp.audio_device);

    cs.set_sp_video_color(sp.video_color);
    cs.set_sp_video_frame(sp.video_frame);
    cs.set_sp_video_hdr(sp.video_hdr);
    cs.set_sp_video_p2p(sp.video_p2p);

    cs.set_sp_sub_tracks(sp.sub_tracks);
    cs.set_sp_sub_style(sp.sub_style);
    cs.set_sp_sub_sync(sp.sub_sync);

    cs.set_sp_play_speed(sp.play_speed);
    cs.set_sp_play_ab(sp.play_ab);
    cs.set_sp_play_chapters(sp.play_chapters);
}

fn toggle_spoiler_flag(sp: &mut ControlSpoilers, key: &str) -> bool {
    let slot = match key {
        "audio_main" => &mut sp.audio_main,
        "audio_fx" => &mut sp.audio_fx,
        "audio_eq" => &mut sp.audio_eq,
        "audio_autoeq" => &mut sp.audio_autoeq,
        "audio_device" => &mut sp.audio_device,
        "video_color" => &mut sp.video_color,
        "video_frame" => &mut sp.video_frame,
        "video_hdr" => &mut sp.video_hdr,
        "video_p2p" => &mut sp.video_p2p,
        "sub_tracks" => &mut sp.sub_tracks,
        "sub_style" => &mut sp.sub_style,
        "sub_sync" => &mut sp.sub_sync,
        "play_speed" => &mut sp.play_speed,
        "play_ab" => &mut sp.play_ab,
        "play_chapters" => &mut sp.play_chapters,
        _ => return false,
    };
    *slot = !*slot;
    true
}

fn current_device_key(st: &AppState) -> String {
    let dev = st.effective_audio_device.borrow();
    let trimmed = dev.trim();
    if trimmed.is_empty() {
        "auto".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sync_autoeq_ui(ui_weak: &Weak<MainWindow>, ctrl_weak: &Weak<ControlWindow>, st: &AppState) {
    let dev = current_device_key(st);
    let (active_name, items) = {
        let hifi = st.audio_hifi.borrow();
        let active = hifi
            .profile_for_device(&dev)
            .map(|p| p.autoeq_name.clone())
            .unwrap_or_default();
        let list = hifi
            .autoeq_profiles
            .iter()
            .map(|p| AutoEqItem {
                name: p.name.clone().into(),
                active: !active.is_empty() && p.name.eq_ignore_ascii_case(&active),
            })
            .collect::<Vec<_>>();
        (active, list)
    };
    st.autoeq_model.set_vec(items);
    for_both_cs(ui_weak, ctrl_weak, |cs| {
        cs.set_active_autoeq(active_name.clone().into());
    });
}

fn sync_autoeq_catalog_ui(
    ui_weak: &Weak<MainWindow>,
    ctrl_weak: &Weak<ControlWindow>,
    st: &AppState,
    status_override: Option<String>,
) {
    let en = is_en(st);
    let (open, busy, count, status, items) = {
        let cat = st.autoeq_catalog.borrow();
        let hifi = st.audio_hifi.borrow();
        let count = cat.entry_count();
        let items: Vec<AutoEqCatalogItem> = if cat.open && count > 0 {
            cat.search(&cat.query)
                .into_iter()
                .map(|entry| {
                    let prof_name = entry.profile_name();
                    let saved = hifi.find_autoeq(&prof_name).is_some();
                    let downloading =
                        cat.busy_profile && cat.downloading_rel_path == entry.rel_path;
                    AutoEqCatalogItem {
                        name: entry.name.clone().into(),
                        source: entry.source.clone().into(),
                        rel_path: entry.rel_path.clone().into(),
                        saved,
                        downloading,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let status = status_override.unwrap_or_else(|| {
            if cat.busy_index {
                if en {
                    "Loading AutoEQ index...".to_string()
                } else {
                    "Загрузка каталога AutoEQ...".to_string()
                }
            } else if cat.busy_profile {
                let name = cat
                    .find_by_rel_path(&cat.downloading_rel_path)
                    .map(|e| e.name.as_str())
                    .unwrap_or("AutoEQ");
                if en {
                    format!("Downloading {name}...")
                } else {
                    format!("Скачивание {name}...")
                }
            } else if count > 0 {
                if en {
                    format!("{count} models cached")
                } else {
                    format!("{count} моделей в кэше")
                }
            } else {
                String::new()
            }
        });
        (cat.open, cat.busy_index, count as i32, status, items)
    };

    st.autoeq_catalog_model.set_vec(items);
    for_both_cs(ui_weak, ctrl_weak, |cs| {
        cs.set_autoeq_catalog_open(open);
        cs.set_autoeq_catalog_busy(busy);
        cs.set_autoeq_catalog_count(count);
        cs.set_autoeq_catalog_status(status.clone().into());
    });
}

pub(super) fn sync_autoeq_catalog_status_lang(ui: &MainWindow, st: &AppState) {
    let ui_weak = ui.as_weak();
    let ctrl_weak = st.control_win.borrow().clone().unwrap_or_default();
    sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, None);
}

fn apply_saved_autoeq_by_name(
    ui_weak: &Weak<MainWindow>,
    ctrl_weak: &Weak<ControlWindow>,
    st: &AppState,
    target_name: &str,
) {
    let en = is_en(st);
    let saved = st.audio_hifi.borrow().find_autoeq(target_name).cloned();
    let Some(saved) = saved else { return };
    let msg = match parse_autoeq_txt(&saved.name, &saved.raw_txt) {
        Ok(parsed) => {
            let preamp = parsed.effective_preamp_db();
            let filters = parsed.to_lavfi_filters();
            if let Err(err) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_autoeq_profile(Some(parsed.name.clone()), preamp, filters)
            {
                warn!("Failed to apply AutoEQ: {err}");
                return;
            }
            let dev = current_device_key(st);
            {
                let mut hifi = st.audio_hifi.borrow_mut();
                let mut prof = hifi.profile_for_device(&dev).cloned().unwrap_or_default();
                prof.autoeq_name = parsed.name.clone();
                hifi.set_profile_for_device(&dev, prof);
            }
            persist_app_config_now(st);
            sync_autoeq_ui(ui_weak, ctrl_weak, st);
            if en {
                format!("AutoEQ: {} (preamp {preamp:.1} dB)", parsed.name)
            } else {
                format!("AutoEQ: {} (преамп {preamp:.1} dB)", parsed.name)
            }
        }
        Err(err) => {
            if en {
                format!("AutoEQ error: {err}")
            } else {
                format!("Ошибка AutoEQ: {err}")
            }
        }
    };
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_status_text(msg.into());
    }
}

/// Обрабатывает события фоновой загрузки каталога и профилей AutoEQ из 200-мс таймера.
pub(super) fn handle_autoeq_catalog_event(ui: &MainWindow, st: &AppState, ev: AutoEqCatalogEvent) {
    let en = is_en(st);
    let ui_weak = ui.as_weak();
    let ctrl_weak = st.control_win.borrow().clone().unwrap_or_default();

    match ev {
        AutoEqCatalogEvent::IndexUpdated { cache } => {
            let count = cache.entries.len();
            {
                let mut cat = st.autoeq_catalog.borrow_mut();
                cat.apply_updated_cache(cache);
                cat.busy_index = false;
            }
            let status = if en {
                format!("{count} models • updated")
            } else {
                format!("{count} моделей • обновлено")
            };
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, Some(status));
            let toast = if en {
                format!("AutoEQ catalog updated: {count} models")
            } else {
                format!("Каталог AutoEQ обновлён: {count} моделей")
            };
            ui.set_status_text(toast.into());
        }
        AutoEqCatalogEvent::IndexNotModified {
            etag,
            updated_at_unix,
        } => {
            let count = {
                let mut cat = st.autoeq_catalog.borrow_mut();
                cat.mark_not_modified(etag, updated_at_unix);
                cat.busy_index = false;
                cat.entry_count()
            };
            let status = if en {
                format!("{count} models • up to date")
            } else {
                format!("{count} моделей • актуально")
            };
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, Some(status));
            let toast = if en {
                format!("AutoEQ catalog is up to date ({count} models)")
            } else {
                format!("Каталог AutoEQ актуален ({count} моделей)")
            };
            ui.set_status_text(toast.into());
        }
        AutoEqCatalogEvent::IndexError { message } => {
            st.autoeq_catalog.borrow_mut().busy_index = false;
            let status = if en {
                format!("Error: {message}")
            } else {
                format!("Ошибка: {message}")
            };
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, Some(status));
            ui.set_status_text(format!("AutoEQ: {message}").into());
        }
        AutoEqCatalogEvent::ProfileDownloaded {
            profile_name,
            raw_txt,
            band_count,
            preamp_db,
        } => {
            {
                let mut cat = st.autoeq_catalog.borrow_mut();
                cat.busy_profile = false;
                cat.downloading_rel_path.clear();
            }

            let parsed = match parse_autoeq_txt(&profile_name, &raw_txt) {
                Ok(p) => p,
                Err(err) => {
                    sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, None);
                    ui.set_status_text(format!("AutoEQ: {err}").into());
                    return;
                }
            };

            let filters = parsed.to_lavfi_filters();
            if let Err(err) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_autoeq_profile(Some(parsed.name.clone()), preamp_db, filters)
            {
                warn!("Failed to apply downloaded AutoEQ: {err}");
                sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, None);
                return;
            }

            let dev = current_device_key(st);
            {
                let mut hifi = st.audio_hifi.borrow_mut();
                hifi.upsert_autoeq(parsed.name.clone(), raw_txt);
                let mut prof = hifi.profile_for_device(&dev).cloned().unwrap_or_default();
                prof.autoeq_name = parsed.name.clone();
                hifi.set_profile_for_device(&dev, prof);
            }
            persist_app_config_now(st);
            sync_autoeq_ui(&ui_weak, &ctrl_weak, st);
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, None);

            let msg = if en {
                format!(
                    "AutoEQ: {} ({band_count} bands, preamp {preamp_db:.1} dB)",
                    parsed.name
                )
            } else {
                format!(
                    "AutoEQ: {} ({band_count} полос, преамп {preamp_db:.1} dB)",
                    parsed.name
                )
            };
            ui.set_status_text(msg.into());
        }
        AutoEqCatalogEvent::ProfileError {
            profile_name,
            message,
        } => {
            {
                let mut cat = st.autoeq_catalog.borrow_mut();
                cat.busy_profile = false;
                cat.downloading_rel_path.clear();
            }
            let status = if en {
                format!("Failed: {message}")
            } else {
                format!("Ошибка: {message}")
            };
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, st, Some(status));
            let msg = format!("AutoEQ ({profile_name}): {message}");
            ui.set_status_text(msg.into());
        }
    }
}

fn persist_active_device_profile(st: &AppState, snap: EqRuntimeState) {
    let dev = current_device_key(st);
    {
        let mut hifi = st.audio_hifi.borrow_mut();
        let autoeq_name = hifi
            .profile_for_device(&dev)
            .map(|p| p.autoeq_name.clone())
            .unwrap_or_default();
        hifi.set_profile_for_device(
            &dev,
            AudioDeviceProfile {
                eq_bands: snap.bands,
                eq_auto_preamp: snap.auto_preamp,
                eq_bypass: snap.bypass,
                autoeq_name,
                normalization: snap.norm,
            },
        );
    }
    persist_app_config_now(st);
}

/// Копирует все поля `ControlState` между главным окном и откреплённым `ControlWindow`.
fn copy_control_state(from: &ControlState<'_>, to: &ControlState<'_>) {
    to.set_active_tab(from.get_active_tab());
    to.set_is_detached(from.get_is_detached());
    to.set_is_pinned(from.get_is_pinned());
    to.set_opacity_pct(from.get_opacity_pct());

    to.set_sp_audio_main(from.get_sp_audio_main());
    to.set_sp_audio_fx(from.get_sp_audio_fx());
    to.set_sp_audio_eq(from.get_sp_audio_eq());
    to.set_sp_audio_autoeq(from.get_sp_audio_autoeq());
    to.set_sp_audio_device(from.get_sp_audio_device());
    to.set_sp_video_color(from.get_sp_video_color());
    to.set_sp_video_frame(from.get_sp_video_frame());
    to.set_sp_video_hdr(from.get_sp_video_hdr());
    to.set_sp_video_p2p(from.get_sp_video_p2p());
    to.set_sp_sub_tracks(from.get_sp_sub_tracks());
    to.set_sp_sub_style(from.get_sp_sub_style());
    to.set_sp_sub_sync(from.get_sp_sub_sync());
    to.set_sp_play_speed(from.get_sp_play_speed());
    to.set_sp_play_ab(from.get_sp_play_ab());
    to.set_sp_play_chapters(from.get_sp_play_chapters());

    to.set_volume(from.get_volume());
    to.set_volume_max(from.get_volume_max());
    to.set_audio_norm(from.get_audio_norm());
    to.set_wasapi_exclusive(from.get_wasapi_exclusive());
    to.set_gapless_enabled(from.get_gapless_enabled());
    to.set_soxr_enabled(from.get_soxr_enabled());
    to.set_audio_dither(from.get_audio_dither());
    to.set_auto_device_profile(from.get_auto_device_profile());
    to.set_replaygain_mode(from.get_replaygain_mode());
    to.set_active_autoeq(from.get_active_autoeq());
    to.set_autoeq_catalog_open(from.get_autoeq_catalog_open());
    to.set_autoeq_catalog_busy(from.get_autoeq_catalog_busy());
    to.set_autoeq_catalog_count(from.get_autoeq_catalog_count());
    to.set_autoeq_catalog_query(from.get_autoeq_catalog_query());
    to.set_autoeq_catalog_status(from.get_autoeq_catalog_status());
    to.set_eq_auto_preamp(from.get_eq_auto_preamp());
    to.set_eq_bypass(from.get_eq_bypass());
    to.set_eq_preset(from.get_eq_preset());
    to.set_eq0(from.get_eq0());
    to.set_eq1(from.get_eq1());
    to.set_eq2(from.get_eq2());
    to.set_eq3(from.get_eq3());
    to.set_eq4(from.get_eq4());
    to.set_eq5(from.get_eq5());
    to.set_eq6(from.get_eq6());
    to.set_eq7(from.get_eq7());
    to.set_eq8(from.get_eq8());
    to.set_eq9(from.get_eq9());
    to.set_eq10(from.get_eq10());
    to.set_eq11(from.get_eq11());
    to.set_eq12(from.get_eq12());
    to.set_eq13(from.get_eq13());
    to.set_eq14(from.get_eq14());

    to.set_p2p_quality(from.get_p2p_quality());
    to.set_brightness(from.get_brightness());
    to.set_contrast(from.get_contrast());
    to.set_gamma(from.get_gamma());
    to.set_saturation(from.get_saturation());
    to.set_aspect_mode(from.get_aspect_mode());
    to.set_video_zoom(from.get_video_zoom());
    to.set_hdr_mode(from.get_hdr_mode());

    to.set_sub_visible(from.get_sub_visible());
    to.set_sub_scale(from.get_sub_scale());
    to.set_sub_pos(from.get_sub_pos());
    to.set_sub_margin_x(from.get_sub_margin_x());
    to.set_sub_outline_pct(from.get_sub_outline_pct());
    to.set_sub_bg_pct(from.get_sub_bg_pct());
    to.set_sub_delay(from.get_sub_delay());

    to.set_playback_speed(from.get_playback_speed());
    to.set_ab_status(from.get_ab_status());
}

fn for_both_cs<F>(ui_weak: &Weak<MainWindow>, ctrl_weak: &Weak<ControlWindow>, mut f: F)
where
    F: FnMut(ControlState<'_>),
{
    if let Some(ui) = ui_weak.upgrade() {
        f(ui.global::<ControlState>());
    }
    if let Some(c) = ctrl_weak.upgrade() {
        f(c.global::<ControlState>());
    }
}

fn sync_audio_devices_model(st: &AppState, model: &VecModel<AudioDeviceItem>) {
    let (devices, cur) = {
        let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
        (p.audio_devices(), p.current_audio_device())
    };
    let items: Vec<AudioDeviceItem> = devices
        .into_iter()
        .map(|(name, label)| {
            let selected = name == cur;
            AudioDeviceItem {
                name: name.into(),
                label: label.into(),
                selected,
            }
        })
        .collect::<Vec<_>>();
    model.set_vec(items);
}

fn capture_control_window_layout(ctrl: &ControlWindow, st: &AppState) {
    let cs = ctrl.global::<ControlState>();
    let mut layout = st.ui_layout.borrow_mut();
    let entry = &mut layout.control_window;
    entry.pinned = cs.get_is_pinned();
    let raw_op = cs.get_opacity_pct();
    entry.opacity_pct = if raw_op.is_finite() {
        raw_op.clamp(25.0, 100.0)
    } else {
        opvs_core::config::DEFAULT_FLOATING_OPACITY_PCT
    };
    let win = ctrl.window();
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

fn restore_or_position_control_window(main_ui: &MainWindow, ctrl: &ControlWindow, st: &AppState) {
    let saved = st.ui_layout.borrow().control_window.clone();
    let scale = main_ui.window().scale_factor().max(0.5);
    let work = win_drop::main_monitor_work_area();

    let (has_saved_size, raw_cw, raw_ch) = if let Some((w, h)) = saved.valid_size() {
        (true, w as i32, h as i32)
    } else {
        let sz = ctrl.window().size();
        (
            false,
            if sz.width >= 200 {
                sz.width as i32
            } else {
                (472.0 * scale).round() as i32
            },
            if sz.height >= 200 {
                sz.height as i32
            } else {
                (580.0 * scale).round() as i32
            },
        )
    };

    let (cw, ch) = match work {
        Some(w) => (
            raw_cw.min(w.width().max(240)),
            raw_ch.min(w.height().max(180)),
        ),
        None => (raw_cw, raw_ch),
    };
    if has_saved_size || cw != raw_cw || ch != raw_ch {
        ctrl.window()
            .set_size(PhysicalSize::new(cw.max(1) as u32, ch.max(1) as u32));
    }

    if let Some((sx, sy)) = saved.valid_position() {
        let (cx, cy) = match work {
            Some(w) => win_drop::clamp_rect_to_work_area(sx, sy, cw, ch, w),
            None => (sx, sy),
        };
        ctrl.window().set_position(PhysicalPosition::new(cx, cy));
    } else {
        let mp = main_ui.window().position();
        let ms = main_ui.window().size();
        let main_rect = WinRect {
            left: mp.x,
            top: mp.y,
            right: mp.x + ms.width as i32,
            bottom: mp.y + ms.height as i32,
        };
        let top_off = (60.0 * scale).round() as i32;
        let inner_margin = (14.0 * scale).round() as i32;
        let (x, y) =
            win_drop::place_floating_in_work_area(main_rect, cw, ch, top_off, inner_margin, work);
        ctrl.window().set_position(PhysicalPosition::new(x, y));
    }
}

fn setup_floating_control_window(opacity_pct: f32, topmost: bool) {
    let alpha = ((opacity_pct.clamp(25.0, 100.0) / 100.0) * 255.0).round() as u8;
    let apply = move || {
        let attached =
            win_drop::attach_floating_window(CONTROL_WIN_TITLE, MAGNET_SNAP_LOGICAL_PX, true, None);
        let _ = win_drop::set_window_opacity_by_title(CONTROL_WIN_TITLE, alpha);
        let _ = win_drop::set_window_topmost_by_title(CONTROL_WIN_TITLE, topmost);
        win_drop::sync_floating_dock_state(CONTROL_WIN_TITLE);
        attached
    };
    if !apply() {
        Timer::single_shot(Duration::from_millis(90), move || {
            let _ = apply();
        });
    }
}

fn apply_opacity_delayed(opacity_pct: f32) {
    let alpha = ((opacity_pct.clamp(25.0, 100.0) / 100.0) * 255.0).round() as u8;
    if !win_drop::set_window_opacity_by_title(CONTROL_WIN_TITLE, alpha) {
        Timer::single_shot(Duration::from_millis(90), move || {
            let _ = win_drop::set_window_opacity_by_title(CONTROL_WIN_TITLE, alpha);
        });
    }
}

fn sync_common_on_open(
    ui: &MainWindow,
    ctrl: &ControlWindow,
    st: &AppState,
    dev_model: &VecModel<AudioDeviceItem>,
) {
    let vmax = st.volume_max.get().clamp(50.0, 130.0);
    let vol = st.user_volume.get().clamp(0.0, vmax);
    let q = st.stream_store.quality().as_str();
    crate::skins::sync_theme_to_control(ui, ctrl);
    for cs in [ui.global::<ControlState>(), ctrl.global::<ControlState>()] {
        cs.set_volume_max(vmax);
        cs.set_volume(vol);
        cs.set_p2p_quality(q.into());
    }
    sync_audio_devices_model(st, dev_model);
}

pub(crate) fn toggle_control_panel(
    main_ui: &MainWindow,
    ctrl: &ControlWindow,
    floating_visible: &Cell<bool>,
    is_detached: &Cell<bool>,
    st: &AppState,
    dev_model: &VecModel<AudioDeviceItem>,
) {
    if is_detached.get() {
        if floating_visible.get() {
            capture_control_window_layout(ctrl, st);
            let ctrl_cs = ctrl.global::<ControlState>();
            let ui_cs = main_ui.global::<ControlState>();
            ui_cs.set_is_pinned(ctrl_cs.get_is_pinned());
            ui_cs.set_opacity_pct(ctrl_cs.get_opacity_pct());
            let _ = ctrl.hide();
            floating_visible.set(false);
            main_ui.set_control_panel_open(false);
            persist_app_config_now(st);
        } else {
            sync_common_on_open(main_ui, ctrl, st, dev_model);
            restore_or_position_control_window(main_ui, ctrl, st);
            if ctrl.show().is_ok() {
                floating_visible.set(true);
                main_ui.set_control_panel_open(true);
                let cs = ctrl.global::<ControlState>();
                setup_floating_control_window(cs.get_opacity_pct(), cs.get_is_pinned());
            }
        }
    } else {
        let docked_open = main_ui.get_right_drawer_open() && main_ui.get_right_drawer_mode() == 2;
        if docked_open {
            main_ui.set_right_drawer_open(false);
            main_ui.set_control_panel_open(false);
        } else {
            sync_common_on_open(main_ui, ctrl, st, dev_model);
            main_ui.set_room_card_open(false);
            main_ui.set_right_drawer_mode(2);
            main_ui.set_right_drawer_open(true);
            main_ui.set_control_panel_open(true);
        }
    }
}

fn open_control_tab(
    ui: &MainWindow,
    ctrl: &ControlWindow,
    vis: &Cell<bool>,
    det: &Cell<bool>,
    st: &AppState,
    dev_model: &VecModel<AudioDeviceItem>,
    tab: i32,
) {
    ui.global::<ControlState>().set_active_tab(tab);
    ctrl.global::<ControlState>().set_active_tab(tab);
    let already_open = if det.get() {
        vis.get()
    } else {
        ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 2
    };
    if !already_open {
        toggle_control_panel(ui, ctrl, vis, det, st, dev_model);
    } else if tab == 0 {
        sync_audio_devices_model(st, dev_model);
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_state_callbacks(
    cs: ControlState<'_>,
    ui_weak: Weak<MainWindow>,
    ctrl_weak: Weak<ControlWindow>,
    st: AppState,
    floating_visible: Rc<Cell<bool>>,
    is_detached: Rc<Cell<bool>>,
    eq_state: Rc<RefCell<EqRuntimeState>>,
    ab_a: Rc<RefCell<Option<f64>>>,
    ab_b: Rc<RefCell<Option<f64>>>,
    dev_model: Rc<VecModel<AudioDeviceItem>>,
    coalescers: SliderCoalescers,
) {
    // Переключение спойлеров-аккордеонов с синхронизацией обоих окон и записью в конфиг
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let dev_model = dev_model.clone();
        cs.on_toggle_spoiler(move |key| {
            let key_str = key.as_str();
            let next_sp = {
                let mut layout = st.ui_layout.borrow_mut();
                if !toggle_spoiler_flag(&mut layout.control_spoilers, key_str) {
                    return;
                }
                layout.control_spoilers.clone()
            };
            if key_str == "audio_device" && next_sp.audio_device {
                sync_audio_devices_model(&st, &dev_model);
            }
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                apply_spoilers_to_cs(&cs, &next_sp)
            });
            persist_app_config_now(&st);
        });
    }

    // Открепить в отдельное окно <-> Прикрепить обратно в стеклянную шторку
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let vis = floating_visible.clone();
        let det = is_detached.clone();
        let dev_model = dev_model.clone();
        cs.on_toggle_detach(move || {
            let (Some(ui), Some(ctrl)) = (ui_weak.upgrade(), ctrl_weak.upgrade()) else {
                return;
            };
            if !det.get() {
                copy_control_state(&ui.global::<ControlState>(), &ctrl.global::<ControlState>());
                det.set(true);
                ui.global::<ControlState>().set_is_detached(true);
                ctrl.global::<ControlState>().set_is_detached(true);
                st.ui_layout.borrow_mut().control_window.detached = true;
                ui.set_right_drawer_open(false);

                sync_common_on_open(&ui, &ctrl, &st, &dev_model);
                restore_or_position_control_window(&ui, &ctrl, &st);
                if ctrl.show().is_ok() {
                    vis.set(true);
                    ui.set_control_panel_open(true);
                    let cs = ctrl.global::<ControlState>();
                    setup_floating_control_window(cs.get_opacity_pct(), cs.get_is_pinned());
                }
                persist_app_config_now(&st);
            } else {
                capture_control_window_layout(&ctrl, &st);
                copy_control_state(&ctrl.global::<ControlState>(), &ui.global::<ControlState>());
                det.set(false);
                ui.global::<ControlState>().set_is_detached(false);
                ctrl.global::<ControlState>().set_is_detached(false);
                st.ui_layout.borrow_mut().control_window.detached = false;
                let _ = ctrl.hide();
                vis.set(false);
                ui.set_room_card_open(false);
                ui.set_right_drawer_mode(2);
                ui.set_right_drawer_open(true);
                ui.set_control_panel_open(true);
                persist_app_config_now(&st);
            }
        });
    }

    // Булавка «поверх всех окон» в откреплённом ControlWindow
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_pinned(move || {
            let next = {
                let mut layout = st.ui_layout.borrow_mut();
                let v = !layout.control_window.pinned;
                layout.control_window.pinned = v;
                v
            };
            for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_is_pinned(next));
            let _ = win_drop::set_window_topmost_by_title(CONTROL_WIN_TITLE, next);
            persist_app_config_now(&st);
        });
    }

    // Закрыть панель (прячет шторку или закрывает плавающее окно с авто-прикреплением обратно в UI)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let vis = floating_visible.clone();
        let det = is_detached.clone();
        cs.on_close_panel(move || {
            if det.get() {
                if let Some(c) = ctrl_weak.upgrade() {
                    capture_control_window_layout(&c, &st);
                    if let Some(ui) = ui_weak.upgrade() {
                        copy_control_state(
                            &c.global::<ControlState>(),
                            &ui.global::<ControlState>(),
                        );
                        ui.global::<ControlState>().set_is_detached(false);
                    }
                    c.global::<ControlState>().set_is_detached(false);
                    let _ = c.hide();
                }
                det.set(false);
                vis.set(false);
                st.ui_layout.borrow_mut().control_window.detached = false;
                persist_app_config_now(&st);
            } else if let Some(ui) = ui_weak.upgrade() {
                ui.set_right_drawer_open(false);
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_control_panel_open(false);
            }
        });
    }

    // Прозрачность плавающего окна (WS_EX_LAYERED)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_opacity(move |pct| {
            if !pct.is_finite() {
                return;
            }
            let clamped = pct.clamp(25.0, 100.0);
            st.ui_layout.borrow_mut().control_window.opacity_pct = clamped;
            for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_opacity_pct(clamped));
            apply_opacity_delayed(clamped);
        });
    }

    // Громкость в пределах заданного потолка (0..volume_max)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_volume(move |vol| {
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
            let eff = (clamped * st.ducking_mult.get()) as f64;
            if st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_volume(eff)
                .is_ok()
            {
                for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_volume(clamped));
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_volume(clamped);
                    sync_playlist_audio(&ui, &st, clamped, ui.get_is_muted());
                }
            }
        });
    }

    // Постоянный потолок громкости (50..130%, сохраняется в конфиг и применяется в PlayerBar)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_volume_max(move |raw_max| {
            if !raw_max.is_finite() {
                return;
            }
            let vmax = raw_max.round().clamp(50.0, 130.0);
            if (vmax - st.volume_max.get()).abs() < 0.5 {
                return;
            }
            st.volume_max.set(vmax);
            let cur_vol = st.user_volume.get();
            let clamped_vol = cur_vol.clamp(0.0, vmax);
            if (clamped_vol - cur_vol).abs() > 0.01 {
                st.user_volume.set(clamped_vol);
                let eff = (clamped_vol * st.ducking_mult.get()) as f64;
                let _ = st
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_volume(eff);
            }
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                cs.set_volume_max(vmax);
                cs.set_volume(clamped_vol);
            });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_volume_max(vmax);
                ui.set_volume(clamped_vol);
                sync_playlist_audio(&ui, &st, clamped_vol, ui.get_is_muted());
                let msg = if is_en(&st) {
                    format!("Max volume: {vmax:.0}%")
                } else {
                    format!("Потолок громкости: {vmax:.0}%")
                };
                ui.set_status_text(msg.into());
            }
            persist_app_config_now(&st);
        });
    }

    // Аудиодорожки текущего файла / P2P мульти-озвучка
    {
        let ui_weak = ui_weak.clone();
        cs.on_select_audio_track(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_select_audio_track(id);
            }
        });
    }

    // Нормализация звука
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_toggle_audio_norm(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let next = !eq_state.borrow().norm;
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_audio_normalization(next)
            {
                Ok(()) => {
                    let snap = {
                        let mut s = eq_state.borrow_mut();
                        s.norm = next;
                        *s
                    };
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_audio_norm(next));
                    persist_active_device_profile(&st, snap);
                    let msg = if next {
                        if en {
                            "Audio normalization enabled"
                        } else {
                            "Нормализация звука включена"
                        }
                    } else if en {
                        "Audio normalization disabled"
                    } else {
                        "Нормализация звука выключена"
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => warn!("Audio normalization error: {err}"),
            }
        });
    }

    // WASAPI Exclusive
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_wasapi_exclusive(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let next = !ui.global::<ControlState>().get_wasapi_exclusive();
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_wasapi_exclusive(next)
            {
                Ok(()) => {
                    st.audio_hifi.borrow_mut().wasapi_exclusive = next;
                    persist_app_config_now(&st);
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_wasapi_exclusive(next));
                    let msg = if next {
                        if en {
                            "WASAPI Exclusive: On (applies on track or device change)"
                        } else {
                            "WASAPI Exclusive: Вкл (применится при смене трека/устройства)"
                        }
                    } else if en {
                        "WASAPI Exclusive: Off"
                    } else {
                        "WASAPI Exclusive: Выкл"
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => warn!("WASAPI Exclusive error: {err}"),
            }
        });
    }

    // Gapless
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_gapless(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let next = !ui.global::<ControlState>().get_gapless_enabled();
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_gapless_audio(next)
            {
                Ok(()) => {
                    st.audio_hifi.borrow_mut().gapless = next;
                    persist_app_config_now(&st);
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_gapless_enabled(next));
                    let msg = if next {
                        if en {
                            "Gapless: On"
                        } else {
                            "Gapless: Вкл"
                        }
                    } else if en {
                        "Gapless: Off"
                    } else {
                        "Gapless: Выкл"
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => warn!("Gapless audio error: {err}"),
            }
        });
    }

    // Студийный ресемплер SoXR VHQ
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_soxr(move || {
            let (next_soxr, dither) = {
                let mut hifi = st.audio_hifi.borrow_mut();
                hifi.soxr_resampler = !hifi.soxr_resampler;
                (hifi.soxr_resampler, hifi.audio_dither)
            };
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_soxr_and_dither(next_soxr, dither)
            {
                Ok(()) => {
                    persist_app_config_now(&st);
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_soxr_enabled(next_soxr));
                    if let Some(ui) = ui_weak.upgrade() {
                        let en = is_en(&st);
                        let msg = if next_soxr {
                            if en {
                                "Resampler: SoXR VHQ (precision=28)"
                            } else {
                                "Ресемплер: SoXR VHQ (precision=28)"
                            }
                        } else if en {
                            "Resampler: standard SWResample"
                        } else {
                            "Ресемплер: стандартный SWResample"
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => {
                    st.audio_hifi.borrow_mut().soxr_resampler = !next_soxr;
                    warn!("Failed to toggle SoXR: {err}");
                }
            }
        });
    }

    // Аудио-дизеринг TPDF
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_audio_dither(move || {
            let (soxr, next_dither) = {
                let mut hifi = st.audio_hifi.borrow_mut();
                hifi.audio_dither = !hifi.audio_dither;
                (hifi.soxr_resampler, hifi.audio_dither)
            };
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_soxr_and_dither(soxr, next_dither)
            {
                Ok(()) => {
                    persist_app_config_now(&st);
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_audio_dither(next_dither));
                    if let Some(ui) = ui_weak.upgrade() {
                        let en = is_en(&st);
                        let msg = if next_dither {
                            if en {
                                "Dither: TPDF (triangular_hp)"
                            } else {
                                "Дизеринг: TPDF (triangular_hp)"
                            }
                        } else if en {
                            "Dither: Off"
                        } else {
                            "Дизеринг: Выкл"
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => {
                    st.audio_hifi.borrow_mut().audio_dither = !next_dither;
                    warn!("Failed to toggle audio dither: {err}");
                }
            }
        });
    }

    // Автопереключение профилей EQ/AutoEQ при смене аудиоустройства
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_auto_device_profile(move || {
            let next = {
                let mut hifi = st.audio_hifi.borrow_mut();
                hifi.auto_switch_device_profile = !hifi.auto_switch_device_profile;
                hifi.auto_switch_device_profile
            };
            persist_app_config_now(&st);
            for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_auto_device_profile(next));
            if let Some(ui) = ui_weak.upgrade() {
                let en = is_en(&st);
                let msg = if next {
                    if en {
                        "EQ/AutoEQ profiles bound per audio output"
                    } else {
                        "Профили EQ/AutoEQ привязаны к каждому аудиовыходу"
                    }
                } else if en {
                    "Single EQ/AutoEQ profile across all devices"
                } else {
                    "Единый профиль EQ/AutoEQ для всех устройств"
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    // ReplayGain
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_replaygain(move |mode| {
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_replaygain(mode.as_str())
            {
                Ok(()) => {
                    st.audio_hifi.borrow_mut().replaygain_mode = mode.to_string();
                    persist_app_config_now(&st);
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                        cs.set_replaygain_mode(mode.clone())
                    });
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status_text(format!("ReplayGain: {}", mode.as_str()).into());
                    }
                }
                Err(err) => warn!("ReplayGain error: {err}"),
            }
        });
    }

    // Импорт AutoEQ (ParametricEQ.txt)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_import_autoeq(move || {
            let ui_weak = ui_weak.clone();
            let ctrl_weak = ctrl_weak.clone();
            let eq_state = eq_state.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let en = is_en(&st);
                let Some(path) = rfd::FileDialog::new()
                    .add_filter("AutoEQ / EqualizerAPO (*.txt)", &["txt"])
                    .pick_file()
                else {
                    return;
                };
                let raw = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(err) => {
                        if let Some(ui) = ui_weak.upgrade() {
                            let msg = if en {
                                format!("AutoEQ read error: {err}")
                            } else {
                                format!("Ошибка чтения AutoEQ: {err}")
                            };
                            ui.set_status_text(msg.into());
                        }
                        return;
                    }
                };
                let name = clean_autoeq_name(&path);
                let parsed = match parse_autoeq_txt(&name, &raw) {
                    Ok(p) => p,
                    Err(err) => {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_status_text(format!("AutoEQ: {err}").into());
                        }
                        return;
                    }
                };

                let preamp = parsed.effective_preamp_db();
                let filters = parsed.to_lavfi_filters();
                let band_count = filters.len();
                if let Err(err) = st
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_autoeq_profile(Some(parsed.name.clone()), preamp, filters)
                {
                    warn!("Failed to apply AutoEQ: {err}");
                    return;
                }

                let snap = *eq_state.borrow();
                let dev = current_device_key(&st);
                {
                    let mut hifi = st.audio_hifi.borrow_mut();
                    hifi.upsert_autoeq(parsed.name.clone(), raw);
                    hifi.set_profile_for_device(
                        &dev,
                        AudioDeviceProfile {
                            eq_bands: snap.bands,
                            eq_auto_preamp: snap.auto_preamp,
                            eq_bypass: snap.bypass,
                            autoeq_name: parsed.name.clone(),
                            normalization: snap.norm,
                        },
                    );
                }
                persist_app_config_now(&st);
                sync_autoeq_ui(&ui_weak, &ctrl_weak, &st);
                if st.autoeq_catalog.borrow().open {
                    sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, &st, None);
                }

                if let Some(ui) = ui_weak.upgrade() {
                    let msg = if en {
                        format!(
                            "AutoEQ: {} ({band_count} bands, preamp {preamp:.1} dB)",
                            parsed.name
                        )
                    } else {
                        format!(
                            "AutoEQ: {} ({band_count} полос, преамп {preamp:.1} dB)",
                            parsed.name
                        )
                    };
                    ui.set_status_text(msg.into());
                }
            });
        });
    }

    // Выбор / отключение профиля AutoEQ
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_select_autoeq(move |raw_name| {
            let target = raw_name.trim().to_string();
            if target.is_empty() {
                let snap = *eq_state.borrow();
                let dev = current_device_key(&st);
                let _ = st
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear_autoeq_profile();
                {
                    let mut hifi = st.audio_hifi.borrow_mut();
                    hifi.set_profile_for_device(
                        &dev,
                        AudioDeviceProfile {
                            eq_bands: snap.bands,
                            eq_auto_preamp: snap.auto_preamp,
                            eq_bypass: snap.bypass,
                            autoeq_name: String::new(),
                            normalization: snap.norm,
                        },
                    );
                }
                persist_app_config_now(&st);
                sync_autoeq_ui(&ui_weak, &ctrl_weak, &st);
                if let Some(ui) = ui_weak.upgrade() {
                    let msg = if is_en(&st) {
                        "AutoEQ disabled"
                    } else {
                        "AutoEQ выключен"
                    };
                    ui.set_status_text(msg.into());
                }
            } else {
                apply_saved_autoeq_by_name(&ui_weak, &ctrl_weak, &st, &target);
            }
        });
    }

    // Удаление импортированного профиля AutoEQ
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_delete_autoeq(move |raw_name| {
            let name = raw_name.trim().to_string();
            if name.is_empty() {
                return;
            }
            let dev = current_device_key(&st);
            let was_active = {
                let mut hifi = st.audio_hifi.borrow_mut();
                let active_now = hifi
                    .profile_for_device(&dev)
                    .map(|p| p.autoeq_name.eq_ignore_ascii_case(&name))
                    .unwrap_or(false);
                hifi.remove_autoeq(&name);
                active_now
            };
            if was_active {
                let _ = st
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear_autoeq_profile();
            }
            persist_app_config_now(&st);
            sync_autoeq_ui(&ui_weak, &ctrl_weak, &st);
            if st.autoeq_catalog.borrow().open {
                sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, &st, None);
            }
            if let Some(ui) = ui_weak.upgrade() {
                let msg = if is_en(&st) {
                    format!("AutoEQ removed: {name}")
                } else {
                    format!("AutoEQ удалён: {name}")
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    // Открыть / свернуть встроенный каталог AutoEQ (ленивая загрузка индекса при первом открытии)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_autoeq_catalog(move || {
            let fetch_etag = {
                let mut cat = st.autoeq_catalog.borrow_mut();
                cat.open = !cat.open;
                if cat.open {
                    cat.ensure_loaded();
                }
                if cat.open && cat.is_empty() && !cat.busy_index {
                    cat.busy_index = true;
                    Some(cat.etag())
                } else {
                    None
                }
            };
            if let Some(etag) = fetch_etag {
                autoeq_bridge::request_index_fetch(
                    etag,
                    st.paths.autoeq_cache_file(),
                    st.autoeq_tx.clone(),
                );
            }
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, &st, None);
        });
    }

    // Обновление индекса AutoEQ (`results/INDEX.md`) с `ETag` / `If-None-Match`
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_refresh_autoeq_catalog(move || {
            let etag = {
                let mut cat = st.autoeq_catalog.borrow_mut();
                if cat.busy_index {
                    return;
                }
                cat.ensure_loaded();
                cat.busy_index = true;
                cat.etag()
            };
            autoeq_bridge::request_index_fetch(
                etag,
                st.paths.autoeq_cache_file(),
                st.autoeq_tx.clone(),
            );
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, &st, None);
        });
    }

    // Живой поиск по загруженному каталогу AutoEQ
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_search_autoeq_catalog(move |query| {
            let q_str = query.to_string();
            st.autoeq_catalog.borrow_mut().query = q_str.clone();
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                if cs.get_autoeq_catalog_query().as_str() != q_str {
                    cs.set_autoeq_catalog_query(q_str.clone().into());
                }
            });
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, &st, None);
        });
    }

    // Скачать и применить один выбранный `ParametricEQ.txt` (или сразу включить, если уже в кэше)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_download_autoeq_entry(move |rel_path| {
            let entry = {
                let cat = st.autoeq_catalog.borrow();
                cat.find_by_rel_path(rel_path.as_str()).cloned()
            };
            let Some(entry) = entry else { return };

            let prof_name = entry.profile_name();
            let already_saved = st.audio_hifi.borrow().find_autoeq(&prof_name).is_some();
            if already_saved {
                apply_saved_autoeq_by_name(&ui_weak, &ctrl_weak, &st, &prof_name);
                return;
            }

            {
                let mut cat = st.autoeq_catalog.borrow_mut();
                if cat.busy_profile {
                    return;
                }
                cat.busy_profile = true;
                cat.downloading_rel_path = entry.rel_path.clone();
            }

            let status = if is_en(&st) {
                format!("Downloading {}...", entry.name)
            } else {
                format!("Скачивание {}...", entry.name)
            };
            sync_autoeq_catalog_ui(&ui_weak, &ctrl_weak, &st, Some(status));
            autoeq_bridge::request_profile_download(entry, st.autoeq_tx.clone());
        });
    }

    // 15-полосный EQ: живой сдвиг без пересборки графа и без записи на диск
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_set_eq_band(move |idx, db| {
            if !(0..EQ_BAND_COUNT as i32).contains(&idx) {
                return;
            }
            let band = idx as usize;
            let clamped = if db.is_finite() {
                db.clamp(-12.0, 12.0)
            } else {
                0.0
            };
            {
                let mut s = eq_state.borrow_mut();
                if (s.bands[band] - clamped).abs() < 0.01 {
                    return;
                }
                s.bands[band] = clamped;
            }
            if let Err(err) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_eq_band_live(band, clamped)
            {
                warn!("EQ live update error: {err}");
            }
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                if cs.get_eq_preset().as_str() != "custom" {
                    cs.set_eq_preset("custom".into());
                }
                set_eq_band_at(&cs, band, clamped);
            });
        });
    }

    // Фиксация перетаскивания EQ: один раз пишем конфиг и при плоском EQ возвращаем чистый bypass
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_commit_eq_band(move |idx, db| {
            let snap = if (0..EQ_BAND_COUNT as i32).contains(&idx) {
                let band = idx as usize;
                let clamped = if db.is_finite() {
                    db.clamp(-12.0, 12.0)
                } else {
                    0.0
                };
                let (changed, snap) = {
                    let mut s = eq_state.borrow_mut();
                    let diff = (s.bands[band] - clamped).abs() >= 0.01;
                    s.bands[band] = clamped;
                    (diff, *s)
                };
                if changed {
                    if let Err(err) = st
                        .player
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .set_eq_band_live(band, clamped)
                    {
                        warn!("EQ live commit error: {err}");
                    }
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                        set_eq_band_at(&cs, band, clamped);
                    });
                }
                snap
            } else {
                *eq_state.borrow()
            };

            if let Err(err) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .commit_eq_graph()
            {
                warn!("EQ graph commit error: {err}");
            }
            if !has_active_eq_bands(&snap.bands) {
                for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                    if cs.get_eq_preset().as_str() != "flat" {
                        cs.set_eq_preset("flat".into());
                    }
                });
            }
            persist_active_device_profile(&st, snap);
        });
    }

    // Опциональный защитный Auto-Preamp для 15-полосного EQ (выключен по умолчанию)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_toggle_eq_auto_preamp(move || {
            let next = !eq_state.borrow().auto_preamp;
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_eq_auto_preamp(next)
            {
                Ok(()) => {
                    let snap = {
                        let mut s = eq_state.borrow_mut();
                        s.auto_preamp = next;
                        *s
                    };
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_eq_auto_preamp(next));
                    persist_active_device_profile(&st, snap);
                    if let Some(ui) = ui_weak.upgrade() {
                        let en = is_en(&st);
                        let msg = if next {
                            if en {
                                "EQ Auto-Preamp: On"
                            } else {
                                "EQ авто-преамп: Вкл"
                            }
                        } else if en {
                            "EQ Auto-Preamp: Off"
                        } else {
                            "EQ авто-преамп: Выкл"
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => warn!("EQ Auto-Preamp error: {err}"),
            }
        });
    }

    // Мгновенный A/B Bypass для EQ и AutoEQ (выключен по умолчанию)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_toggle_eq_bypass(move || {
            let next = !eq_state.borrow().bypass;
            match st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_eq_bypass(next)
            {
                Ok(()) => {
                    let snap = {
                        let mut s = eq_state.borrow_mut();
                        s.bypass = next;
                        *s
                    };
                    for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_eq_bypass(next));
                    persist_active_device_profile(&st, snap);
                    if let Some(ui) = ui_weak.upgrade() {
                        let en = is_en(&st);
                        let msg = if next {
                            if en {
                                "EQ / AutoEQ bypassed"
                            } else {
                                "EQ / AutoEQ в обходе (Bypass)"
                            }
                        } else if en {
                            "EQ / AutoEQ active"
                        } else {
                            "EQ / AutoEQ активен"
                        };
                        ui.set_status_text(msg.into());
                    }
                }
                Err(err) => warn!("EQ bypass error: {err}"),
            }
        });
    }

    // Пресеты 15-полосного EQ
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        cs.on_apply_eq_preset(move |id| {
            let vals = eq_preset_values(id.as_str());
            let snap = {
                let mut s = eq_state.borrow_mut();
                s.bands = vals;
                *s
            };
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                cs.set_eq_preset(id.clone());
                sync_eq_sliders(&cs, &vals);
            });
            if let Err(err) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_eq_bands(&vals)
            {
                warn!("EQ preset error: {err}");
            }
            persist_active_device_profile(&st, snap);
        });
    }

    // Аудиоустройства + автопереключение профиля EQ/AutoEQ на выбранное устройство
    {
        let st = st.clone();
        let dev_model = dev_model.clone();
        cs.on_refresh_audio_devices(move || {
            sync_audio_devices_model(&st, &dev_model);
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let eq_state = eq_state.clone();
        let st = st.clone();
        let dev_model = dev_model.clone();
        cs.on_select_audio_device(move |name| {
            let new_dev = name.to_string();
            if let Err(err) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_audio_device(&new_dev)
            {
                warn!("Failed to switch audio device: {err}");
                return;
            }

            let prev_dev = current_device_key(&st);
            let snap = *eq_state.borrow();

            let switched_profile = {
                let mut hifi = st.audio_hifi.borrow_mut();
                let prev_autoeq = hifi
                    .profile_for_device(&prev_dev)
                    .map(|p| p.autoeq_name.clone())
                    .unwrap_or_default();
                hifi.set_profile_for_device(
                    &prev_dev,
                    AudioDeviceProfile {
                        eq_bands: snap.bands,
                        eq_auto_preamp: snap.auto_preamp,
                        eq_bypass: snap.bypass,
                        autoeq_name: prev_autoeq,
                        normalization: snap.norm,
                    },
                );
                hifi.audio_device = new_dev.clone();

                if hifi.auto_switch_device_profile {
                    let target = hifi
                        .profile_for_device(&new_dev)
                        .cloned()
                        .unwrap_or_default();
                    let autoeq_applied = {
                        let mut p = st.player.lock().unwrap_or_else(|e| e.into_inner());
                        apply_device_profile_to_player(&mut p, &hifi, &target)
                    };
                    Some((target, autoeq_applied))
                } else {
                    None
                }
            };
            *st.effective_audio_device.borrow_mut() = new_dev.clone();

            persist_app_config_now(&st);
            sync_audio_devices_model(&st, &dev_model);
            sync_autoeq_ui(&ui_weak, &ctrl_weak, &st);

            if let Some((prof, autoeq_applied)) = switched_profile {
                *eq_state.borrow_mut() = EqRuntimeState {
                    bands: prof.eq_bands,
                    auto_preamp: prof.eq_auto_preamp,
                    bypass: prof.eq_bypass,
                    norm: prof.normalization,
                };
                let preset_id = if has_active_eq_bands(&prof.eq_bands) {
                    "custom"
                } else {
                    "flat"
                };
                for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                    cs.set_audio_norm(prof.normalization);
                    cs.set_eq_auto_preamp(prof.eq_auto_preamp);
                    cs.set_eq_bypass(prof.eq_bypass);
                    cs.set_eq_preset(preset_id.into());
                    sync_eq_sliders(&cs, &prof.eq_bands);
                });
                if let Some(ui) = ui_weak.upgrade() {
                    let en = is_en(&st);
                    let msg = match autoeq_applied {
                        Some(aeq) => {
                            if en {
                                format!("Audio output: {new_dev} • AutoEQ: {aeq}")
                            } else {
                                format!("Аудиовыход: {new_dev} • AutoEQ: {aeq}")
                            }
                        }
                        None if has_active_eq_bands(&prof.eq_bands) => {
                            if en {
                                format!("Audio output: {new_dev} • EQ profile loaded")
                            } else {
                                format!("Аудиовыход: {new_dev} • профиль EQ загружен")
                            }
                        }
                        None => {
                            if en {
                                format!("Audio output: {new_dev}")
                            } else {
                                format!("Аудиовыход: {new_dev}")
                            }
                        }
                    };
                    ui.set_status_text(msg.into());
                }
            } else if let Some(ui) = ui_weak.upgrade() {
                let msg = if is_en(&st) {
                    format!("Audio output: {new_dev}")
                } else {
                    format!("Аудиовыход: {new_dev}")
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    // Качество P2P-раздачи
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_p2p_quality(move |id| {
            let preset = P2pQualityPreset::from_id(id.as_str());
            st.stream_store.set_quality(preset);
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                cs.set_p2p_quality(preset.as_str().into())
            });
            let switched_live =
                if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                    st.stream_mesh
                        .host_update_quality(preset.video_bitrate_kbps(), preset.max_height())
                        .is_ok()
                } else {
                    false
                };
            if let Some(ui) = ui_weak.upgrade() {
                let en = is_en(&st);
                let msg = if switched_live {
                    if en {
                        format!("P2P stream switched to {}", preset.label())
                    } else {
                        format!("P2P-раздача переключена на {}", preset.label())
                    }
                } else if en {
                    format!("P2P stream quality: {}", preset.label())
                } else {
                    format!("Качество P2P-раздачи: {}", preset.label())
                };
                ui.set_status_text(msg.into());
            }
        });
    }

    // Видео-эквалайзер, Aspect, Zoom, HDR->SDR (коалесцированный ~40 Гц живой предпросмотр)
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let slot = coalescers.video_eq.clone();
        cs.on_apply_video_eq(move |b, c, g, s| {
            let vals = (
                b.clamp(-100, 100),
                c.clamp(-100, 100),
                g.clamp(-100, 100),
                s.clamp(-100, 100),
            );
            let st_apply = st.clone();
            let ui_w = ui_weak.clone();
            let ctrl_w = ctrl_weak.clone();
            dispatch_coalesced(&slot, vals, move |(b, c, g, s)| {
                let _ = st_apply
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_video_eq(b, c, g, s);
                for_both_cs(&ui_w, &ctrl_w, |cs| {
                    if (cs.get_brightness() - b as f32).abs() > 0.01 {
                        cs.set_brightness(b as f32);
                    }
                    if (cs.get_contrast() - c as f32).abs() > 0.01 {
                        cs.set_contrast(c as f32);
                    }
                    if (cs.get_gamma() - g as f32).abs() > 0.01 {
                        cs.set_gamma(g as f32);
                    }
                    if (cs.get_saturation() - s as f32).abs() > 0.01 {
                        cs.set_saturation(s as f32);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let eq_slot = coalescers.video_eq.clone();
        let zoom_slot = coalescers.video_zoom.clone();
        cs.on_reset_video_eq(move || {
            let now = Instant::now();
            eq_slot.borrow_mut().reset((0, 0, 0, 0), now);
            zoom_slot.borrow_mut().reset(0, now);
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                cs.set_brightness(0.0);
                cs.set_contrast(0.0);
                cs.set_gamma(0.0);
                cs.set_saturation(0.0);
                cs.set_aspect_mode("auto".into());
                cs.set_video_zoom(0.0);
                cs.set_hdr_mode("auto".into());
            });
            let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
            let _ = p.set_video_eq(0, 0, 0, 0);
            let _ = p.set_video_aspect("auto");
            let _ = p.set_video_zoom(0.0);
            let _ = p.set_hdr_tone_mapping("auto");
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_aspect(move |mode| {
            let _ = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_video_aspect(mode.as_str());
            for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_aspect_mode(mode.clone()));
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let slot = coalescers.video_zoom.clone();
        cs.on_set_zoom(move |z| {
            if !z.is_finite() {
                return;
            }
            let pct = (z.clamp(-0.5, 1.5) * 100.0).round() as i32;
            let st_apply = st.clone();
            let ui_w = ui_weak.clone();
            let ctrl_w = ctrl_weak.clone();
            dispatch_coalesced(&slot, pct, move |p| {
                let zf = p as f32 / 100.0;
                let _ = st_apply
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_video_zoom(zf as f64);
                for_both_cs(&ui_w, &ctrl_w, |cs| {
                    if (cs.get_video_zoom() - zf).abs() > 0.005 {
                        cs.set_video_zoom(zf);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_hdr_mode(move |mode| {
            let _ = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_hdr_tone_mapping(mode.as_str());
            for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_hdr_mode(mode.clone()));
        });
    }

    // Субтитры
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_toggle_sub_visible(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let next = !ui.global::<ControlState>().get_sub_visible();
            if st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_sub_visibility(next)
                .is_ok()
            {
                for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_sub_visible(next));
                let msg = if next {
                    if en {
                        "Subtitles shown"
                    } else {
                        "Субтитры показаны"
                    }
                } else if en {
                    "Subtitles hidden"
                } else {
                    "Субтитры скрыты"
                };
                ui.set_status_text(msg.into());
            }
        });
    }
    {
        let ui_weak = ui_weak.clone();
        cs.on_select_sub_track(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_select_sub_track(id);
            }
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_load_external_sub(move || {
            let ui_weak = ui_weak.clone();
            let ctrl_weak = ctrl_weak.clone();
            let st = st.clone();
            crate::defer_ui(move || {
                let en = is_en(&st);
                let Some(path) = rfd::FileDialog::new()
                    .add_filter(
                        if en {
                            "Subtitles (.srt / .ass / .vtt)"
                        } else {
                            "Субтитры (.srt / .ass / .vtt)"
                        },
                        SUB_EXTS,
                    )
                    .pick_file()
                else {
                    return;
                };
                let res = {
                    let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = p.set_sub_visibility(true);
                    p.add_subtitle_file(&path)
                };
                match res {
                    Ok(name) => {
                        for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_sub_visible(true));
                        if let Some(ui) = ui_weak.upgrade() {
                            let msg = if en {
                                format!("Subtitles: {name}")
                            } else {
                                format!("Субтитры: {name}")
                            };
                            ui.set_status_text(msg.into());
                        }
                    }
                    Err(err) => {
                        warn!("Failed to load external subtitles: {err}");
                        if let Some(ui) = ui_weak.upgrade() {
                            let msg = if en {
                                format!("Subtitle error: {err}")
                            } else {
                                format!("Ошибка субтитров: {err}")
                            };
                            ui.set_status_text(msg.into());
                        }
                    }
                }
            });
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let slot = coalescers.sub_style.clone();
        cs.on_apply_sub_style(move |scale, pos, margin_x, delay| {
            if !scale.is_finite() || !delay.is_finite() {
                return;
            }
            let vals = (
                (scale.clamp(0.4, 2.5) * 100.0).round() as i32,
                pos.clamp(0, 100),
                margin_x.clamp(0, 200),
                (delay.clamp(-30.0, 30.0) * 10.0).round() as i32,
            );
            let st_apply = st.clone();
            let ui_w = ui_weak.clone();
            let ctrl_w = ctrl_weak.clone();
            dispatch_coalesced(&slot, vals, move |(sc_p, p, mx, d_t)| {
                let sc = sc_p as f32 / 100.0;
                let d = d_t as f32 / 10.0;
                let _ = st_apply
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_sub_style(sc as f64, p, mx, d as f64);
                for_both_cs(&ui_w, &ctrl_w, |cs| {
                    if (cs.get_sub_scale() - sc).abs() > 0.005 {
                        cs.set_sub_scale(sc);
                    }
                    if (cs.get_sub_pos() - p as f32).abs() > 0.01 {
                        cs.set_sub_pos(p as f32);
                    }
                    if (cs.get_sub_margin_x() - mx as f32).abs() > 0.01 {
                        cs.set_sub_margin_x(mx as f32);
                    }
                    if (cs.get_sub_delay() - d).abs() > 0.02 {
                        cs.set_sub_delay(d);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let slot = coalescers.sub_appearance.clone();
        cs.on_apply_sub_appearance(move |outline_pct, bg_pct| {
            let vals = (outline_pct.clamp(0, 100), bg_pct.clamp(0, 100));
            let st_apply = st.clone();
            let ui_w = ui_weak.clone();
            let ctrl_w = ctrl_weak.clone();
            dispatch_coalesced(&slot, vals, move |(o, b)| {
                let _ = st_apply
                    .player
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_sub_appearance(o, b);
                for_both_cs(&ui_w, &ctrl_w, |cs| {
                    if (cs.get_sub_outline_pct() - o as f32).abs() > 0.01 {
                        cs.set_sub_outline_pct(o as f32);
                    }
                    if (cs.get_sub_bg_pct() - b as f32).abs() > 0.01 {
                        cs.set_sub_bg_pct(b as f32);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let style_slot = coalescers.sub_style.clone();
        let app_slot = coalescers.sub_appearance.clone();
        cs.on_reset_sub_style(move || {
            let now = Instant::now();
            style_slot.borrow_mut().reset((100, 100, 25, 0), now);
            app_slot.borrow_mut().reset((65, 0), now);
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                cs.set_sub_visible(true);
                cs.set_sub_scale(1.0);
                cs.set_sub_pos(100.0);
                cs.set_sub_margin_x(25.0);
                cs.set_sub_outline_pct(65.0);
                cs.set_sub_bg_pct(0.0);
                cs.set_sub_delay(0.0);
            });
            let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
            let _ = p.set_sub_visibility(true);
            let _ = p.set_sub_style(1.0, 100, 25, 0.0);
            let _ = p.set_sub_appearance(65, 0);
        });
    }

    // Просмотр
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        cs.on_set_speed(move |raw_spd| {
            if !raw_spd.is_finite() {
                return;
            }
            let spd = raw_spd.clamp(0.25, 4.0);
            let en = is_en(&st);
            if is_guest_locked(&st.party_store) {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_status_text(
                        if en {
                            "Speed control is locked by host"
                        } else {
                            "Управление скоростью заблокировано хостом"
                        }
                        .into(),
                    );
                }
                return;
            }
            if st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_speed(spd as f64)
                .is_ok()
            {
                for_both_cs(&ui_weak, &ctrl_weak, |cs| cs.set_playback_speed(spd));
                broadcast_sync(
                    &st,
                    SyncCommand::Rate {
                        rate: spd as f64,
                        seq: 0,
                    },
                );
                if let Some(ui) = ui_weak.upgrade() {
                    let msg = if en {
                        format!("Speed: {spd:.2}x")
                    } else {
                        format!("Скорость: {spd:.2}x")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui_weak.clone();
        cs.on_frame_step(move |fwd| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_frame_step(fwd);
            }
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let ab_a = ab_a.clone();
        let ab_b = ab_b.clone();
        cs.on_set_ab_point(move |is_b| {
            if let Ok(pos) = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_ab_loop_point(is_b)
            {
                if is_b {
                    *ab_b.borrow_mut() = Some(pos);
                } else {
                    *ab_a.borrow_mut() = Some(pos);
                }
                let a_s = ab_a.borrow().map(format_time).unwrap_or_else(|| "—".into());
                let b_s = ab_b.borrow().map(format_time).unwrap_or_else(|| "—".into());
                let txt = format!("A: {a_s}  |  B: {b_s}");
                for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                    cs.set_ab_status(txt.clone().into())
                });
            }
        });
    }
    {
        let ui_weak = ui_weak.clone();
        let ctrl_weak = ctrl_weak.clone();
        let st = st.clone();
        let ab_a = ab_a.clone();
        let ab_b = ab_b.clone();
        cs.on_clear_ab_loop(move || {
            let _ = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_ab_loop();
            *ab_a.borrow_mut() = None;
            *ab_b.borrow_mut() = None;
            for_both_cs(&ui_weak, &ctrl_weak, |cs| {
                cs.set_ab_status("A: —  |  B: —".into())
            });
        });
    }
    {
        let ui_weak = ui_weak.clone();
        cs.on_skip_opening(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_skip_opening();
            }
        });
    }
    {
        let ui_weak = ui_weak.clone();
        cs.on_jump_to_chapter(move |idx| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_jump_to_chapter(idx);
            }
        });
    }
}

pub(crate) fn bind_control_and_context_menu(
    ui: &MainWindow,
    ctrl: &ControlWindow,
    st: &AppState,
) -> (Rc<Cell<bool>>, Rc<VecModel<AudioDeviceItem>>) {
    *st.control_win.borrow_mut() = Some(ctrl.as_weak());
    crate::skins::sync_theme_to_control(ui, ctrl);
    let init_ctrl_layout = st.ui_layout.borrow().control_window.clone();
    let init_spoilers = st.ui_layout.borrow().control_spoilers.clone();
    let floating_visible = Rc::new(Cell::new(false));
    let is_detached = Rc::new(Cell::new(init_ctrl_layout.detached));

    let dev_key = current_device_key(st);
    let (init_wasapi, init_gapless, init_soxr, init_dither, init_auto_dev, init_rg, init_prof) = {
        let hifi = st.audio_hifi.borrow();
        (
            hifi.wasapi_exclusive,
            hifi.gapless,
            hifi.soxr_resampler,
            hifi.audio_dither,
            hifi.auto_switch_device_profile,
            hifi.normalized_replaygain_mode().to_string(),
            hifi.profile_for_device(&dev_key)
                .cloned()
                .unwrap_or_default(),
        )
    };

    let init_vmax = st.volume_max.get().clamp(50.0, 130.0);
    let init_vol = st.user_volume.get().clamp(0.0, init_vmax);
    let eq_state = Rc::new(RefCell::new(EqRuntimeState {
        bands: init_prof.eq_bands,
        auto_preamp: init_prof.eq_auto_preamp,
        bypass: init_prof.eq_bypass,
        norm: init_prof.normalization,
    }));
    let ab_a = Rc::new(RefCell::new(Option::<f64>::None));
    let ab_b = Rc::new(RefCell::new(Option::<f64>::None));
    let dev_model = Rc::new(VecModel::<AudioDeviceItem>::default());
    let coalescers = SliderCoalescers::new();
    let init_preset = if has_active_eq_bands(&init_prof.eq_bands) {
        "custom"
    } else {
        "flat"
    };

    for cs in [ui.global::<ControlState>(), ctrl.global::<ControlState>()] {
        cs.set_is_detached(init_ctrl_layout.detached);
        cs.set_is_pinned(init_ctrl_layout.pinned);
        cs.set_opacity_pct(init_ctrl_layout.normalized_opacity());
        apply_spoilers_to_cs(&cs, &init_spoilers);

        cs.set_volume_max(init_vmax);
        cs.set_volume(init_vol);
        cs.set_wasapi_exclusive(init_wasapi);
        cs.set_gapless_enabled(init_gapless);
        cs.set_soxr_enabled(init_soxr);
        cs.set_audio_dither(init_dither);
        cs.set_auto_device_profile(init_auto_dev);
        cs.set_replaygain_mode(init_rg.clone().into());
        cs.set_audio_norm(init_prof.normalization);
        cs.set_eq_auto_preamp(init_prof.eq_auto_preamp);
        cs.set_eq_bypass(init_prof.eq_bypass);
        cs.set_eq_preset(init_preset.into());
        sync_eq_sliders(&cs, &init_prof.eq_bands);

        cs.set_autoeq_profiles(ModelRc::from(st.autoeq_model.clone()));
        cs.set_autoeq_catalog_results(ModelRc::from(st.autoeq_catalog_model.clone()));
        cs.set_audio_devices(ModelRc::from(dev_model.clone()));
        cs.set_audio_tracks(ModelRc::from(st.audio_model.clone()));
        cs.set_sub_tracks(ModelRc::from(st.sub_model.clone()));
        cs.set_chapters(ModelRc::from(st.chapters_model.clone()));
        bind_state_callbacks(
            cs,
            ui.as_weak(),
            ctrl.as_weak(),
            st.clone(),
            floating_visible.clone(),
            is_detached.clone(),
            eq_state.clone(),
            ab_a.clone(),
            ab_b.clone(),
            dev_model.clone(),
            coalescers.clone(),
        );
    }

    sync_autoeq_ui(&ui.as_weak(), &ctrl.as_weak(), st);
    sync_autoeq_catalog_ui(&ui.as_weak(), &ctrl.as_weak(), st, None);

    // Переключение панели по кнопке в PlayerBar или F7
    {
        let ui_weak = ui.as_weak();
        let ctrl_weak = ctrl.as_weak();
        let vis = floating_visible.clone();
        let det = is_detached.clone();
        let st = st.clone();
        let dev_model = dev_model.clone();
        ui.on_toggle_control_panel(move || {
            if let (Some(ui), Some(ctrl)) = (ui_weak.upgrade(), ctrl_weak.upgrade()) {
                toggle_control_panel(&ui, &ctrl, &vis, &det, &st, &dev_model);
            }
        });
    }

    // Открытие вкладки «Аудио» в обоих окнах (из AudioStage и SignalPathPopover)
    {
        let ui_weak = ui.as_weak();
        let ctrl_weak = ctrl.as_weak();
        let vis = floating_visible.clone();
        let det = is_detached.clone();
        let st = st.clone();
        let dev_model = dev_model.clone();
        ui.on_open_audio_controls(move || {
            if let (Some(ui), Some(ctrl)) = (ui_weak.upgrade(), ctrl_weak.upgrade()) {
                open_control_tab(&ui, &ctrl, &vis, &det, &st, &dev_model, 0);
            }
        });
    }

    // Нативное перетаскивание откреплённого окна (магнит + sticky-follow в win_drop::floating_wndproc)
    ctrl.on_start_window_drag(move || {
        let _ = win_drop::begin_window_drag_by_title(CONTROL_WIN_TITLE);
    });

    // Системное закрытие (Alt+F4 / крестик на панели задач) ведём через тот же close_panel
    {
        let ctrl_weak = ctrl.as_weak();
        ctrl.window().on_close_requested(move || {
            if let Some(ctrl) = ctrl_weak.upgrade() {
                ctrl.global::<ControlState>().invoke_close_panel();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    // Нативное ПКМ-меню видео-холста и аудио-сцены
    {
        let ui_weak = ui.as_weak();
        let ctrl_weak = ctrl.as_weak();
        let vis = floating_visible.clone();
        let det = is_detached.clone();
        let st = st.clone();
        let dev_model = dev_model.clone();
        ui.on_open_context_menu(move |_kind, _payload| {
            let ui_weak = ui_weak.clone();
            let ctrl_weak = ctrl_weak.clone();
            let vis = vis.clone();
            let det = det.clone();
            let st = st.clone();
            let dev_model = dev_model.clone();
            crate::defer_ui(move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                let en = is_en(&st);
                let ps = ui.global::<PlaylistState>();
                let playlist_open = (ui.get_right_drawer_open() && ui.get_right_drawer_mode() == 1)
                    || (ps.get_is_detached() && ps.get_is_visible());

                let has_media = ui.get_has_video();
                let in_room = ui.get_party_in_room();
                let is_host = ui.get_party_is_host();
                let items = vec![
                    PopupMenuItem::Action {
                        id: 1,
                        label: if en {
                            "Open File..."
                        } else {
                            "Открыть файл..."
                        }
                        .into(),
                        checked: false,
                        enabled: true,
                    },
                    PopupMenuItem::Action {
                        id: 2,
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
                        id: 3,
                        label: if en {
                            "Tracks & Subtitles"
                        } else {
                            "Дорожки и субтитры"
                        }
                        .into(),
                        checked: false,
                        enabled: true,
                    },
                    PopupMenuItem::Action {
                        id: 4,
                        label: if en {
                            "Playlist & History"
                        } else {
                            "Плейлист и история"
                        }
                        .into(),
                        checked: playlist_open,
                        enabled: true,
                    },
                    PopupMenuItem::Action {
                        id: 5,
                        label: if en {
                            "Control Panel (F7)"
                        } else {
                            "Панель управления (F7)"
                        }
                        .into(),
                        checked: ui.get_control_panel_open(),
                        enabled: true,
                    },
                    PopupMenuItem::Separator,
                    PopupMenuItem::Action {
                        id: 6,
                        label: if ui.get_p2p_broadcasting() {
                            if en {
                                "Stop P2P Stream"
                            } else {
                                "Остановить P2P-раздачу"
                            }
                        } else if en {
                            "Stream File to Room (P2P)"
                        } else {
                            "Раздать файл в Комнату (P2P)"
                        }
                        .into(),
                        checked: ui.get_p2p_broadcasting(),
                        enabled: in_room && is_host && has_media,
                    },
                    PopupMenuItem::Action {
                        id: 7,
                        label: if en {
                            "Always on Top"
                        } else {
                            "Поверх всех окон"
                        }
                        .into(),
                        checked: ui.get_is_pinned(),
                        enabled: true,
                    },
                    PopupMenuItem::Action {
                        id: 8,
                        label: if en {
                            "Fullscreen"
                        } else {
                            "Полный экран"
                        }
                        .into(),
                        checked: ui.get_is_fullscreen(),
                        enabled: true,
                    },
                    PopupMenuItem::Separator,
                    PopupMenuItem::Action {
                        id: 9,
                        label: if en { "Settings" } else { "Настройки" }.into(),
                        checked: false,
                        enabled: true,
                    },
                    PopupMenuItem::Action {
                        id: 10,
                        label: if en {
                            "Diagnostics (F12)"
                        } else {
                            "Дебаггер (F12)"
                        }
                        .into(),
                        checked: ui.get_debug_open(),
                        enabled: true,
                    },
                ];

                if let Some(cmd) = win_drop::show_popup_menu(&items) {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    match cmd {
                        1 => ui.invoke_open_file(),
                        2 => ui.invoke_toggle_play(),
                        3 => {
                            if let Some(ctrl) = ctrl_weak.upgrade() {
                                open_control_tab(&ui, &ctrl, &vis, &det, &st, &dev_model, 0);
                            }
                        }
                        4 => ui.invoke_toggle_playlist_panel(),
                        5 => {
                            if let Some(ctrl) = ctrl_weak.upgrade() {
                                toggle_control_panel(&ui, &ctrl, &vis, &det, &st, &dev_model);
                            }
                        }
                        6 => ui.invoke_p2p_toggle_broadcast(),
                        7 => {
                            let next = !ui.get_is_pinned();
                            ui.set_is_pinned(next);
                            let _ = win_drop::set_window_topmost_by_title("OPVS", next);
                        }
                        8 => ui.invoke_toggle_fullscreen(),
                        9 => {
                            super::popups::open_settings_window(&ui, -1);
                        }
                        10 => {
                            let next = !ui.get_debug_open();
                            ui.set_debug_open(next);
                            win_drop::set_debug_open_flag(next);
                        }
                        _ => {}
                    }
                }
            });
        });
    }

    (floating_visible, dev_model)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use opvs_core::config::ControlSpoilers;
    use opvs_player::{has_active_eq_bands, EQ_BAND_COUNT};

    use super::{eq_preset_values, toggle_spoiler_flag, CoalescedSlot, SLIDER_DISPATCH_MS};

    #[test]
    fn eq_presets_produce_15_bounded_bands() {
        assert_eq!(eq_preset_values("flat"), [0.0; EQ_BAND_COUNT]);
        assert!(!has_active_eq_bands(&eq_preset_values("flat")));

        for id in ["bass", "vocal", "rock", "metal"] {
            let vals = eq_preset_values(id);
            assert!(has_active_eq_bands(&vals), "preset {id} should be active");
            for v in vals {
                assert!(v.is_finite() && (-12.0..=12.0).contains(&v));
            }
        }
    }

    #[test]
    fn coalesced_slot_throttles_bursts_flushes_tail_and_respects_reset() {
        let mut slot = CoalescedSlot::new();
        let t0 = Instant::now();

        // Первый сдвиг уходит мгновенно, дубликат игнорируется
        assert_eq!(slot.submit(10, t0), (true, false));
        assert_eq!(
            slot.submit(10, t0 + Duration::from_millis(1)),
            (false, false)
        );

        // Серия внутри окна коалесцируется и взводит таймер один раз
        assert_eq!(
            slot.submit(11, t0 + Duration::from_millis(5)),
            (false, true)
        );
        assert_eq!(
            slot.submit(12, t0 + Duration::from_millis(10)),
            (false, false)
        );
        assert_eq!(
            slot.submit(15, t0 + Duration::from_millis(15)),
            (false, false)
        );

        // Таймер досылает строго последнее значение
        assert_eq!(
            slot.flush(t0 + Duration::from_millis(SLIDER_DISPATCH_MS)),
            Some(15)
        );
        assert_eq!(
            slot.flush(t0 + Duration::from_millis(SLIDER_DISPATCH_MS + 1)),
            None
        );

        // Reset внутри окна отменяет отложенный тик
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(slot.submit(20, t1), (true, false));
        assert_eq!(
            slot.submit(25, t1 + Duration::from_millis(5)),
            (false, true)
        );
        slot.reset(0, t1 + Duration::from_millis(10));
        assert_eq!(slot.flush(t1 + Duration::from_millis(30)), None);
    }

    #[test]
    fn toggle_spoiler_flag_flips_all_sections_and_rejects_unknown() {
        let mut sp = ControlSpoilers::default();
        assert!(sp.audio_main);
        assert!(!sp.audio_eq);

        for key in [
            "audio_main",
            "audio_fx",
            "audio_eq",
            "audio_autoeq",
            "audio_device",
            "video_color",
            "video_frame",
            "video_hdr",
            "video_p2p",
            "sub_tracks",
            "sub_style",
            "sub_sync",
            "play_speed",
            "play_ab",
            "play_chapters",
        ] {
            assert!(toggle_spoiler_flag(&mut sp, key), "unknown key: {key}");
        }
        assert!(!sp.audio_main);
        assert!(sp.audio_fx);
        assert!(sp.audio_eq);
        assert!(sp.audio_autoeq);
        assert!(sp.audio_device);
        assert!(!sp.video_color);
        assert!(sp.video_frame);
        assert!(sp.video_hdr);
        assert!(sp.video_p2p);
        assert!(!sp.sub_tracks);
        assert!(sp.sub_style);
        assert!(sp.sub_sync);
        assert!(!sp.play_speed);
        assert!(sp.play_ab);
        assert!(sp.play_chapters);
        assert!(!toggle_spoiler_flag(&mut sp, "nonexistent"));
    }
}
