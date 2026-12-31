use std::path::{Path, PathBuf};
use std::time::Instant;

use mod_p2p_stream::{HostStreamParams, MeshRole, RemoteAudioTrack, StreamMesh, VideoCodecPref};
use mod_party::protocol::EncryptedEnvelope;
use mod_party::{
    parse_invite_code, resolve_ice_servers_blocking, PartyMesh, PartyStore, PartyTransport,
    SyncCommand, WatchShareKind,
};
use mod_voice::VoiceMesh;
use mod_web::{normalize_web_url, BlockerKind, WebAppKind};
use opvs_core::config::{normalize_bookmark_key, WebBookmark};
use opvs_core::{TurnMode, TurnSettings};
use opvs_ui::MainWindow;
use slint::ComponentHandle;
use tracing::{error, info, warn};

use super::ui_sync::{
    build_module_items, format_bytes, format_debug_telemetry, persist_app_config_now,
    sync_library_ui, sync_p2p_ui, sync_party_ui, sync_turn_ui, sync_voice_ui, sync_web_ui,
};
use crate::web_bridge::{self, UrlRoute};
use crate::{
    format_time, has_ext, AppState, GuestStreamSession, TurnResolveResult, WebTaskResult,
    AUDIO_EXTS,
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

pub(super) fn is_safe_http_url(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    low.starts_with("http://") || low.starts_with("https://")
}

fn is_allowed_direct_stream_url(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    low.starts_with("http://")
        || low.starts_with("https://")
        || low.starts_with("rtsp://")
        || low.starts_with("rtmp://")
}

pub(super) fn restore_own_ice_servers(st: &AppState) {
    let own = st.own_ice_servers.borrow().clone();
    *st.active_ice_servers.borrow_mut() = own.clone();
    st.party_mesh.set_ice_servers(own.clone(), false);
    st.voice_mesh.set_ice_servers(own.clone(), false);
    st.stream_mesh.set_ice_servers(own, false);
}

pub(super) fn remote_peer_ids(store: &PartyStore) -> Vec<String> {
    let snap = store.snapshot();
    snap.peers
        .into_iter()
        .filter(|p| p.peer_id != snap.local_peer_id)
        .map(|p| p.peer_id)
        .collect()
}

/// Список удалённых участников, принявших текущую P2P-раздачу хоста (без `Solo`-гостей).
pub(super) fn p2p_viewer_peer_ids(store: &PartyStore) -> Vec<String> {
    let snap = store.snapshot();
    let Some(offer) = snap.active_watch_offer.as_ref() else {
        return Vec::new();
    };
    if offer.kind != WatchShareKind::P2pStream || offer.host_peer_id != snap.local_peer_id {
        return Vec::new();
    }
    let sid = offer.session_id.as_str();
    snap.peers
        .into_iter()
        .filter(|p| p.peer_id != snap.local_peer_id && p.watch_session_id.as_deref() == Some(sid))
        .map(|p| p.peer_id)
        .collect()
}

/// Отправляет зашифрованный конверт напрямую по P2P PartyMesh, если канал открыт ко всем пирам;
/// иначе безопасно уходит через Dual-Active WSS.
pub(super) fn publish_room_envelope(st: &AppState, env: &EncryptedEnvelope) {
    let remotes = remote_peer_ids(&st.party_store);
    if !remotes.is_empty() && st.party_mesh.send_broadcast(env, &remotes) {
        return;
    }
    if let Err(err) = st.party_transport.publish(env) {
        warn!("mod-party: failed to publish envelope to WSS: {err}");
    }
}

pub(crate) fn flush_party_signals(
    party_mesh: &PartyMesh,
    party_store: &PartyStore,
    party_transport: &PartyTransport,
) {
    for sig in party_mesh.drain_outgoing_signals() {
        match party_store.send_rtc_signal(&sig.target_peer_id, sig.payload) {
            Ok(env) => {
                if let Err(err) = party_transport.publish(&env) {
                    warn!("mod-party: failed to send WebRTC signal to WSS: {err}");
                }
            }
            Err(err) => warn!("mod-party: failed to encrypt WebRTC signal: {err}"),
        }
    }
}

pub(crate) fn flush_voice_signals(
    voice_mesh: &VoiceMesh,
    party_store: &PartyStore,
    party_transport: &PartyTransport,
) {
    for sig in voice_mesh.drain_outgoing_signals() {
        match party_store.send_rtc_signal(&sig.target_peer_id, sig.payload) {
            Ok(env) => {
                if let Err(err) = party_transport.publish(&env) {
                    warn!("mod-voice: failed to send WebRTC signal to WSS: {err}");
                }
            }
            Err(err) => warn!("mod-voice: failed to encrypt WebRTC signal: {err}"),
        }
    }
}

pub(crate) fn flush_stream_signals(
    stream_mesh: &StreamMesh,
    party_store: &PartyStore,
    party_transport: &PartyTransport,
) {
    for sig in stream_mesh.drain_outgoing_signals() {
        match party_store.send_rtc_signal(&sig.target_peer_id, sig.payload) {
            Ok(env) => {
                if let Err(err) = party_transport.publish(&env) {
                    warn!("mod-p2p-stream: failed to send WebRTC signal to WSS: {err}");
                }
            }
            Err(err) => warn!("mod-p2p-stream: failed to encrypt WebRTC signal: {err}"),
        }
    }
}

pub(crate) fn stop_p2p_stream(ui: &MainWindow, st: &AppState, send_hangup: bool) {
    if !st.stream_mesh.is_active() {
        return;
    }
    let role = st.stream_mesh.role();
    let was_host = role == MeshRole::Host;
    let was_guest = role == MeshRole::Guest;
    let was_multi = st.guest_stream_session.borrow().multi_audio;
    st.stream_mesh.stop();
    if send_hangup {
        flush_stream_signals(&st.stream_mesh, &st.party_store, &st.party_transport);
        if was_host {
            if let Ok(Some(end_env)) = st
                .party_store
                .stop_hosted_watch_session_if_kind(WatchShareKind::P2pStream)
            {
                publish_room_envelope(st, &end_env);
                sync_party_ui(ui, st);
            }
        }
    }
    *st.guest_stream_session.borrow_mut() = GuestStreamSession::default();
    if was_multi {
        st.audio_model.set_vec(Vec::new());
    }
    if was_guest && st.current_path.borrow().is_empty() && !ui.get_web_active() {
        let _ = st.player.lock().unwrap_or_else(|e| e.into_inner()).stop();
        ui.set_has_video(false);
        ui.set_is_playing(false);
        ui.set_is_stopped(false);
        ui.set_position(0.0);
        ui.set_duration(0.0);
        ui.set_pos_text("00:00".into());
        ui.set_dur_text("00:00".into());
        ui.set_media_title("OPVS".into());
        ui.set_skip_op_visible(false);
    }
    sync_p2p_ui(ui, st);
}

pub(crate) fn is_guest_locked(store: &PartyStore) -> bool {
    let snap = store.snapshot();
    snap.is_in_shared_watch() && snap.controls_locked && !snap.is_host
}

pub(crate) fn broadcast_sync(st: &AppState, cmd: SyncCommand) {
    if !st.party_store.snapshot().is_in_shared_watch() {
        return;
    }
    match st.party_store.send_sync(cmd) {
        Ok(env) => publish_room_envelope(st, &env),
        Err(err) => warn!("Syncplay: command not sent: {err}"),
    }
}

/// Делится текущим контентом (Веб-кинотеатр / Syncplay / Прямой поток / P2P-стрим) с комнатой.
pub(crate) fn share_current_watch(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let snap = st.party_store.snapshot();
    if !snap.in_room {
        ui.set_status_text(
            tr(
                en,
                "Join a Watch-Party room first",
                "Сначала войди в комнату Пати",
            )
            .into(),
        );
        return;
    }
    if !snap.can_share_watch() {
        ui.set_status_text(
            tr(
                en,
                "Sharing is locked by host",
                "Запуск общего просмотра заблокирован хостом",
            )
            .into(),
        );
        return;
    }

    // 1. Активная P2P-раздача от хоста
    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
        let m = st
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics();
        if let Some(env) = st
            .party_store
            .hosted_watch_offer_envelope(Some(m.position), Some(m.paused))
        {
            publish_room_envelope(st, &env);
            ui.set_status_text(
                tr(
                    en,
                    "P2P stream invitation re-sent to room",
                    "Приглашение на P2P-стрим отправлено комнате",
                )
                .into(),
            );
            return;
        }
    }

    // 2. Активный Веб-кинотеатр
    let web_snap = st.web_store.snapshot();
    if let Some(url) = web_snap.active_url {
        let title = web_snap
            .page_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let ui_t = ui.get_media_title().to_string();
                if ui_t.trim().is_empty() {
                    web_bridge::display_host(&url)
                } else {
                    ui_t
                }
            });
        match st.party_store.share_watch_session(
            WatchShareKind::WebTheater,
            title,
            url,
            0.0,
            0.0,
            false,
            String::new(),
            false,
        ) {
            Ok((offer, env)) => {
                publish_room_envelope(st, &env);
                let _ = st.web_host.request_sync_state();
                sync_party_ui(ui, st);
                let msg = if en {
                    format!("Shared web watch: {}", offer.title)
                } else {
                    format!("Приглашение в веб-кинотеатр: {}", offer.title)
                };
                ui.set_status_text(msg.into());
            }
            Err(err) => ui.set_status_text(format!("{err}").into()),
        }
        return;
    }

    // 3. Локальный файл (Syncplay) или прямой поток (URL)
    if ui.get_has_video() && !ui.get_is_stopped() {
        let m = st
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics();
        let cur_path = st.current_path.borrow().clone();
        let (kind, title, url) = if !cur_path.is_empty() {
            let title = Path::new(&cur_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ui.get_media_title().to_string());
            (WatchShareKind::SyncplayLocal, title, String::new())
        } else if let Some(stream_url) = st.last_direct_stream_url.borrow().clone() {
            let title = ui.get_media_title().to_string();
            (WatchShareKind::SyncplayStream, title, stream_url)
        } else {
            ui.set_status_text(
                tr(
                    en,
                    "Open a file, stream or website to share",
                    "Открой файл, поток или сайт, чтобы поделиться",
                )
                .into(),
            );
            return;
        };

        match st.party_store.share_watch_session(
            kind,
            title,
            url,
            m.duration,
            m.position,
            m.paused,
            String::new(),
            false,
        ) {
            Ok((offer, env)) => {
                publish_room_envelope(st, &env);
                sync_party_ui(ui, st);
                let msg = if en {
                    format!("Shared with room: {}", offer.title)
                } else {
                    format!("Отправлено приглашение комнате: {}", offer.title)
                };
                ui.set_status_text(msg.into());
            }
            Err(err) => ui.set_status_text(format!("{err}").into()),
        }
        return;
    }

    ui.set_status_text(
        tr(
            en,
            "Open a file, stream or website to share",
            "Открой файл, поток или сайт, чтобы поделиться",
        )
        .into(),
    );
}

/// Принимает входящее приглашение (из верхней полоски или из карточки комнаты).
fn accept_watch_session_ui(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let snap = st.party_store.snapshot();
    let Some(preview) = snap.pending_watch_invite.or(snap.active_watch_offer) else {
        return;
    };

    // Проверяем готовность транспорта/URL/локального файла ДО отправки join_env в комнату
    match preview.kind {
        WatchShareKind::WebTheater => {
            if !is_safe_http_url(&preview.url) {
                ui.set_status_text(
                    tr(
                        en,
                        "Blocked unsafe invite URL (only HTTP/HTTPS allowed)",
                        "Небезопасная ссылка приглашения отклонена (только HTTP/HTTPS)",
                    )
                    .into(),
                );
                return;
            }
        }
        WatchShareKind::SyncplayStream => {
            if !is_safe_http_url(&preview.url) {
                ui.set_status_text(
                    tr(
                        en,
                        "Blocked unsafe stream URL (only HTTP/HTTPS allowed)",
                        "Небезопасная ссылка потока отклонена (только HTTP/HTTPS)",
                    )
                    .into(),
                );
                return;
            }
            if !open_direct_stream(ui, st, &preview.url, false) {
                return;
            }
        }
        WatchShareKind::P2pStream => {
            if !st.stream_store.is_active() {
                ui.set_status_text(
                    tr(
                        en,
                        "mod-p2p-stream module is disabled",
                        "Модуль mod-p2p-stream выключен",
                    )
                    .into(),
                );
                return;
            }
            let already_guest =
                st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest;
            if !already_guest {
                if let Err(err) = st.stream_mesh.start_guest(snap.local_peer_id) {
                    error!("Failed to start P2P receiver: {err}");
                    let msg = if en {
                        format!("P2P receiver error: {err}")
                    } else {
                        format!("Ошибка приёмника: {err}")
                    };
                    ui.set_status_text(msg.into());
                    sync_party_ui(ui, st);
                    return;
                }
            }
        }
        WatchShareKind::SyncplayLocal => {
            let has_local =
                ui.get_has_video() && !ui.get_is_stopped() && !st.current_path.borrow().is_empty();
            if !has_local {
                let msg = if en {
                    format!("Open local file first to join Syncplay: {}", preview.title)
                } else {
                    format!(
                        "Сначала открой локальный файл для Syncplay: {}",
                        preview.title
                    )
                };
                ui.set_status_text(msg.into());
                return;
            }
        }
    }

    let (offer, join_env) = match st.party_store.accept_watch_session(None) {
        Ok(pair) => pair,
        Err(err) => {
            if preview.kind == WatchShareKind::P2pStream {
                stop_p2p_stream(ui, st, false);
            }
            ui.set_status_text(format!("{err}").into());
            return;
        }
    };

    publish_room_envelope(st, &join_env);
    ui.set_room_card_open(false);

    match offer.kind {
        WatchShareKind::WebTheater => {
            web_bridge::open_web_url(ui, st, &offer.url, false);
            let msg = if en {
                format!("Joined web watch: {}", offer.title)
            } else {
                format!("Вход в веб-кинотеатр: {}", offer.title)
            };
            ui.set_status_text(msg.into());
        }
        WatchShareKind::SyncplayStream => {
            let seek_pos = offer.position.is_finite().then_some(offer.position);
            if seek_pos.is_some_and(|p| p > 0.5) || offer.paused {
                let mut p = st.player.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = seek_pos.filter(|p| *p > 0.5) {
                    let _ = p.seek_absolute(pos);
                    ui.set_position(pos as f32);
                    ui.set_pos_text(format_time(pos).into());
                }
                if offer.paused {
                    let _ = p.set_paused(true);
                    ui.set_is_playing(false);
                }
            }
            let msg = if en {
                format!("Joined stream: {}", offer.title)
            } else {
                format!("Вход в поток: {}", offer.title)
            };
            ui.set_status_text(msg.into());
        }
        WatchShareKind::P2pStream => {
            sync_p2p_ui(ui, st);
            let msg = if en {
                format!("Connecting to P2P stream: {}...", offer.title)
            } else {
                format!("Подключение к P2P-стриму: {}...", offer.title)
            };
            ui.set_status_text(msg.into());
        }
        WatchShareKind::SyncplayLocal => {
            let mut p = st.player.lock().unwrap_or_else(|e| e.into_inner());
            if offer.position.is_finite() && offer.position > 0.5 {
                let _ = p.seek_absolute(offer.position);
                ui.set_position(offer.position as f32);
                ui.set_pos_text(format_time(offer.position).into());
            }
            let _ = p.set_paused(offer.paused);
            ui.set_is_playing(!offer.paused);
            drop(p);
            ui.set_active_nav(0);
            let msg = if en {
                format!("Joined Syncplay ({})", offer.title)
            } else {
                format!("Подключён к Syncplay ({})", offer.title)
            };
            ui.set_status_text(msg.into());
        }
    }

    sync_party_ui(ui, st);
}

fn leave_watch_session_ui(ui: &MainWindow, st: &AppState) {
    let en = is_en(st);
    let was_initiator = st.party_store.snapshot().is_watch_host();

    if st.stream_mesh.is_active() {
        stop_p2p_stream(ui, st, true);
    }
    if let Ok(Some(env)) = st.party_store.leave_watch_session() {
        publish_room_envelope(st, &env);
    }
    let _ = st
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_speed(1.0);
    super::playback::sync_speed_across_windows(ui, st, 1.0);
    sync_party_ui(ui, st);
    sync_p2p_ui(ui, st);

    let msg = if was_initiator {
        tr(en, "Shared watch ended", "Совместный просмотр завершён")
    } else {
        tr(en, "Switched to Solo mode", "Переключён в раздельный режим")
    };
    ui.set_status_text(msg.into());
}

fn direct_stream_title(url: &str) -> String {
    let path_part = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(seg) = path_part.rsplit('/').next() {
        if !seg.is_empty() && seg.contains('.') {
            return seg.to_string();
        }
    }
    web_bridge::display_host(url)
}

pub(super) fn open_direct_stream(
    ui: &MainWindow,
    st: &AppState,
    url: &str,
    broadcast_to_party: bool,
) -> bool {
    let en = is_en(st);
    let trimmed = url.trim();
    if !is_allowed_direct_stream_url(trimmed) {
        warn!(url = %trimmed, "Rejected non-network URI for direct stream");
        ui.set_status_text(
            tr(
                en,
                "Unsupported stream URL scheme",
                "Неподдерживаемая схема ссылки потока",
            )
            .into(),
        );
        return false;
    }

    web_bridge::close_web_session(ui, st);
    stop_p2p_stream(ui, st, true);
    st.scrub_preview.borrow_mut().clear();
    ui.set_has_scrub_preview(false);

    let title = direct_stream_title(trimmed);
    let path_only = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let is_audio = has_ext(Path::new(path_only), AUDIO_EXTS);

    match st
        .player
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_stream(trimmed, None, &title)
    {
        Ok(()) => {
            st.current_path.borrow_mut().clear();
            *st.last_direct_stream_url.borrow_mut() = Some(trimmed.to_string());
            let now = Instant::now();
            st.last_top_activity.set(now);
            st.last_dock_activity.set(now);
            ui.set_top_osd_visible(true);
            ui.set_dock_osd_visible(true);
            ui.set_media_title(title.clone().into());
            ui.set_has_video(true);
            ui.set_is_stopped(false);
            ui.set_is_audio_mode(is_audio);
            ui.set_is_playing(true);
            ui.set_skip_op_visible(false);
            ui.set_active_nav(0);
            let host = web_bridge::display_host(trimmed);
            let msg = if en {
                format!("Direct stream: {host}")
            } else {
                format!("Прямой поток: {host}")
            };
            ui.set_status_text(msg.into());
            if broadcast_to_party {
                broadcast_sync(
                    st,
                    SyncCommand::StreamUrl {
                        url: trimmed.to_string(),
                        title,
                        quality_idx: 0,
                    },
                );
            }
            ui.window().request_redraw();
            true
        }
        Err(err) => {
            error!("Failed to open direct stream in libmpv: {err}");
            let msg = if en {
                format!("Stream error: {err}")
            } else {
                format!("Ошибка потока: {err}")
            };
            ui.set_status_text(msg.into());
            false
        }
    }
}

pub(super) fn route_and_open_url(
    ui: &MainWindow,
    st: &AppState,
    raw: &str,
    broadcast_to_party: bool,
) -> bool {
    let Some(route) = web_bridge::classify_url(raw) else {
        return false;
    };
    if is_guest_locked(&st.party_store) {
        ui.set_status_text(
            tr(
                is_en(st),
                "Opening links is locked by host",
                "Запуск ссылок заблокирован хостом",
            )
            .into(),
        );
        return true;
    }
    match route {
        UrlRoute::DirectMedia(url) => {
            open_direct_stream(ui, st, &url, broadcast_to_party);
        }
        UrlRoute::WebSite(url) => {
            web_bridge::open_web_url(ui, st, &url, broadcast_to_party);
        }
    }
    true
}

pub(super) fn bind_debug_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_copy_debug_dump(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let (win_i, ply_i, mod_i) = format_debug_telemetry(&ui, &st);
            let header = format!(
                "=== OPVS DIAGNOSTIC DUMP ===\n[WINDOW]\n{win_i}\n\n[PLAYER]\n{ply_i}\n\n[MODULES]\n{mod_i}\n"
            );
            let dump = st.log_buffer.format_dump(&header);
            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(dump)) {
                Ok(()) => {
                    info!("Diagnostic dump copied to clipboard");
                    ui.set_status_text(
                        tr(
                            en,
                            "Diagnostic dump copied to clipboard",
                            "Дамп диагностики скопирован в буфер",
                        )
                        .into(),
                    );
                }
                Err(err) => {
                    error!("Failed to copy diagnostic dump to clipboard: {err}");
                    let msg = if en {
                        format!("Clipboard error: {err}")
                    } else {
                        format!("Ошибка буфера: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_clear_cache(move || {
            let (wave_prev, wave_disk_bytes) = st.audio_assets.borrow().clear_wave_cache();
            let (thumb_prev_entries, thumb_disk_bytes) =
                st.thumbs.borrow_mut().clear_cache(&st.library_model);
            let idx_bytes = st.library_store.indexer().clear_disk_cache();
            let freed_bytes = wave_disk_bytes
                .max(wave_prev.approx_bytes as u64)
                .saturating_add(thumb_disk_bytes)
                .saturating_add(idx_bytes);
            let freed_str = format_bytes(freed_bytes);
            info!(
                wave_entries = wave_prev.entries,
                wave_bytes = wave_disk_bytes,
                thumb_entries = thumb_prev_entries,
                thumb_bytes = thumb_disk_bytes,
                index_bytes = idx_bytes,
                "Disk, thumbnail and waveform LRU cache cleared"
            );
            if let Some(ui) = ui_weak.upgrade() {
                let en = is_en(&st);
                let msg = if en {
                    format!(
                        "Cache cleared: {} waveforms, {} thumbs ({freed_str})",
                        wave_prev.entries, thumb_prev_entries
                    )
                } else {
                    format!(
                        "Кэш очищен: {} волн, {} превью ({freed_str})",
                        wave_prev.entries, thumb_prev_entries
                    )
                };
                ui.set_status_text(msg.into());
                if ui.get_debug_open() {
                    let (win_i, ply_i, mod_i) = format_debug_telemetry(&ui, &st);
                    ui.set_debug_window_info(win_i.into());
                    ui.set_debug_player_info(ply_i.into());
                    ui.set_debug_modules_info(mod_i.into());
                }
            }
        });
    }
    {
        let st = st.clone();
        ui.on_clear_debug_logs(move || {
            st.log_buffer.clear();
            st.debug_logs_model.set_vec(Vec::new());
            info!("Log buffer cleared");
        });
    }
}

pub(super) fn bind_party_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_create_room(move |nick| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            restore_own_ice_servers(&st);
            match st.party_store.create_room(nick.as_str()) {
                Ok((invite, hello)) => {
                    let local_id = st.party_store.snapshot().local_peer_id;
                    if let Err(err) = st.party_mesh.start(local_id, Vec::new()) {
                        warn!("Failed to start P2P PartyMesh: {err}");
                    }
                    let store_for_hello = st.party_store.clone();
                    let hello_provider = std::sync::Arc::new(move || {
                        store_for_hello
                            .hello_envelope()
                            .ok()
                            .or_else(|| Some(hello.clone()))
                    });
                    if let Err(err) = st
                        .party_transport
                        .connect_with_hello_provider(&invite.room_id, hello_provider)
                    {
                        error!("WSS start error: {err}");
                        st.party_mesh.stop();
                        st.party_store.leave_room();
                        restore_own_ice_servers(&st);
                        let msg = if en {
                            format!("WSS error: {err}")
                        } else {
                            format!("Ошибка WSS: {err}")
                        };
                        ui.set_status_text(msg.into());
                    } else {
                        let msg = if en {
                            format!(
                                "Room {} created (E2EE {})",
                                invite.room_id, invite.fingerprint
                            )
                        } else {
                            format!(
                                "Создана комната {} (E2EE {})",
                                invite.room_id, invite.fingerprint
                            )
                        };
                        ui.set_status_text(msg.into());
                    }
                    sync_party_ui(&ui, &st);
                }
                Err(err) => {
                    error!("Room creation error: {err}");
                    let msg = if en {
                        format!("Error: {err}")
                    } else {
                        format!("Ошибка: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_join_room(move |nick, raw_invite| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let (room_id, key_b64) = match parse_invite_code(raw_invite.as_str()) {
                Ok(pair) => pair,
                Err(err) => {
                    ui.set_status_text(format!("{err}").into());
                    return;
                }
            };
            restore_own_ice_servers(&st);
            match st.party_store.join_room(nick.as_str(), &room_id, &key_b64) {
                Ok(hello) => {
                    let local_id = st.party_store.snapshot().local_peer_id;
                    if let Err(err) = st.party_mesh.start(local_id, Vec::new()) {
                        warn!("Failed to start P2P PartyMesh: {err}");
                    }
                    let store_for_hello = st.party_store.clone();
                    let hello_provider = std::sync::Arc::new(move || {
                        store_for_hello
                            .hello_envelope()
                            .ok()
                            .or_else(|| Some(hello.clone()))
                    });
                    if let Err(err) = st
                        .party_transport
                        .connect_with_hello_provider(&room_id, hello_provider)
                    {
                        error!("WSS connect error: {err}");
                        st.party_mesh.stop();
                        st.party_store.leave_room();
                        restore_own_ice_servers(&st);
                        let msg = if en {
                            format!("WSS error: {err}")
                        } else {
                            format!("Ошибка WSS: {err}")
                        };
                        ui.set_status_text(msg.into());
                    } else {
                        let msg = if en {
                            format!("Joining room {room_id}...")
                        } else {
                            format!("Вход в комнату {room_id}...")
                        };
                        ui.set_status_text(msg.into());
                    }
                    sync_party_ui(&ui, &st);
                }
                Err(err) => {
                    error!("Room join error: {err}");
                    let msg = if en {
                        format!("Join error: {err}")
                    } else {
                        format!("Ошибка входа: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let lang = st.config_language.clone();
        ui.on_party_paste_invite(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = lang.borrow().eq_ignore_ascii_case("en");
            match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                Ok(text) => ui.set_party_invite_input(text.trim().into()),
                Err(err) => {
                    let msg = if en {
                        format!("Clipboard empty: {err}")
                    } else {
                        format!("Буфер пуст: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let lang = st.config_language.clone();
        ui.on_party_paste_turn_field(move |field| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = lang.borrow().eq_ignore_ascii_case("en");
            match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                Ok(text) => {
                    let clean = text.trim();
                    match field.as_str() {
                        "expressturn_user" => ui.set_turn_expressturn_user(clean.into()),
                        "expressturn_pass" => ui.set_turn_expressturn_pass(clean.into()),
                        "cf_token_id" => ui.set_turn_cf_token_id(clean.into()),
                        "cf_api_token" => ui.set_turn_cf_api_token(clean.into()),
                        "custom_json" => ui.set_turn_custom_json(clean.into()),
                        _ => {}
                    }
                }
                Err(err) => {
                    let msg = if en {
                        format!("Clipboard empty: {err}")
                    } else {
                        format!("Буфер пуст: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_leave_room(move || {
            let en = is_en(&st);
            let ui_opt = ui_weak.upgrade();
            if let Some(ref ui) = ui_opt {
                stop_p2p_stream(ui, &st, true);
            } else if st.stream_mesh.is_active() {
                let was_multi = st.guest_stream_session.borrow().multi_audio;
                st.stream_mesh.stop();
                flush_stream_signals(&st.stream_mesh, &st.party_store, &st.party_transport);
                *st.guest_stream_session.borrow_mut() = GuestStreamSession::default();
                if was_multi {
                    st.audio_model.set_vec(Vec::new());
                }
            }
            if let Ok(Some(env)) = st.party_store.leave_watch_session() {
                let _ = st.party_transport.publish(&env);
            }
            if st.voice_mesh.is_active() {
                st.voice_mesh.stop();
                flush_voice_signals(&st.voice_mesh, &st.party_store, &st.party_transport);
                st.voice_store.stop_audio();
            }
            if st.party_mesh.is_active() {
                st.party_mesh.stop();
                flush_party_signals(&st.party_mesh, &st.party_store, &st.party_transport);
            }
            st.party_transport.disconnect();
            st.party_store.leave_room();
            restore_own_ice_servers(&st);
            let _ = st
                .player
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_speed(1.0);
            if let Some(ui) = ui_opt {
                super::playback::sync_speed_across_windows(&ui, &st, 1.0);
                sync_turn_ui(&ui, &st, None);
                sync_party_ui(&ui, &st);
                sync_voice_ui(&ui, &st);
                sync_p2p_ui(&ui, &st);
                ui.set_status_text(tr(en, "Left the room", "Выход из комнаты").into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_copy_invite(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let snap = st.party_store.snapshot();
            if !snap.in_room {
                return;
            }
            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(snap.invite_code)) {
                Ok(()) => ui.set_status_text(
                    tr(
                        en,
                        "Room invite copied to clipboard",
                        "Инвайт комнаты скопирован в буфер",
                    )
                    .into(),
                ),
                Err(err) => {
                    let msg = if en {
                        format!("Clipboard error: {err}")
                    } else {
                        format!("Ошибка буфера: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_chat_opened(move || {
            let max_id = st
                .party_store
                .snapshot()
                .chat
                .iter()
                .map(|m| m.id)
                .max()
                .unwrap_or(0);
            st.party_chat_unread.borrow_mut().mark_read(max_id);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_party_chat_unread(0);
                ui.set_party_chat_toast_visible(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_send_chat(move |text| {
            let Some(ui) = ui_weak.upgrade() else { return };
            match st.party_store.send_chat(text.as_str()) {
                Ok(env) => {
                    publish_room_envelope(&st, &env);
                    sync_party_ui(&ui, &st);
                }
                Err(err) => warn!("Chat send error: {err}"),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_send_reaction(move |tag| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Ok(env) = st.party_store.send_reaction(tag.as_str()) {
                publish_room_envelope(&st, &env);
                sync_party_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_toggle_ready(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Ok((_, env)) = st.party_store.toggle_ready() {
                publish_room_envelope(&st, &env);
                sync_party_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_toggle_lock(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let next = !st.party_store.snapshot().controls_locked;
            if let Ok(env) = st.party_store.set_controls_locked(next) {
                publish_room_envelope(&st, &env);
                sync_party_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_kick_peer(move |peer_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            match st.party_store.kick_peer(peer_id.as_str()) {
                Ok(env) => {
                    // Команды модерации шлём гарантированно через WSS
                    let _ = st.party_transport.publish(&env);
                    let remaining = remote_peer_ids(&st.party_store);
                    st.party_mesh.sync_peers(remaining.clone());
                    if st.voice_mesh.is_active() {
                        st.voice_mesh.sync_peers(remaining);
                    }
                    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                        st.stream_mesh
                            .sync_peers(p2p_viewer_peer_ids(&st.party_store));
                    }
                    sync_party_ui(&ui, &st);
                    ui.set_status_text(
                        tr(
                            en,
                            "Participant kicked from room",
                            "Участник исключён из комнаты",
                        )
                        .into(),
                    );
                }
                Err(err) => ui.set_status_text(format!("{err}").into()),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_transfer_host(move |peer_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            match st.party_store.transfer_host(peer_id.as_str()) {
                Ok(env) => {
                    let _ = st.party_transport.publish(&env);
                    if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                        stop_p2p_stream(&ui, &st, true);
                    }
                    sync_party_ui(&ui, &st);
                    ui.set_status_text(
                        tr(en, "Host role transferred", "Права хоста переданы").into(),
                    );
                }
                Err(err) => ui.set_status_text(format!("{err}").into()),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_share_watch(move || {
            if let Some(ui) = ui_weak.upgrade() {
                share_current_watch(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_join_watch(move || {
            if let Some(ui) = ui_weak.upgrade() {
                accept_watch_session_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_leave_watch(move || {
            if let Some(ui) = ui_weak.upgrade() {
                leave_watch_session_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_accept_invite(move || {
            if let Some(ui) = ui_weak.upgrade() {
                accept_watch_session_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_party_decline_invite(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if st.party_store.decline_watch_invite() {
                sync_party_ui(&ui, &st);
                let en = is_en(&st);
                ui.set_status_text(
                    tr(
                        en,
                        "Invitation declined (you can join later from Room)",
                        "Приглашение отклонено (можно зайти позже в Комнате)",
                    )
                    .into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_turn_apply(
            move |mode_idx, e_user, e_pass, cf_id, cf_tok, custom_json| {
                let Some(ui) = ui_weak.upgrade() else { return };
                if ui.get_turn_busy() {
                    return;
                }
                let en = is_en(&st);
                let incoming = TurnSettings {
                    mode: TurnMode::from_index(mode_idx),
                    expressturn_user: e_user.to_string(),
                    expressturn_pass: e_pass.to_string(),
                    cloudflare_token_id: cf_id.to_string(),
                    cloudflare_api_token: cf_tok.to_string(),
                    custom_json: custom_json.to_string(),
                };
                let merged = incoming.merge_preserving_secrets(&st.turn_settings.borrow());
                ui.set_turn_busy(true);
                ui.set_turn_status(
                    tr(
                        en,
                        "Applying TURN settings...",
                        "Применение настроек TURN...",
                    )
                    .into(),
                );

                let tx = st.turn_tx.clone();
                std::thread::spawn(move || {
                    let res = resolve_ice_servers_blocking(&merged, 12);
                    let _ = tx.send(TurnResolveResult {
                        settings: merged,
                        result: res,
                        silent: false,
                    });
                });
            },
        );
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_turn_quick_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_turn_busy() {
                return;
            }
            let en = is_en(&st);
            let cur = st.turn_settings.borrow().clone();
            let target_mode = if cur.mode == TurnMode::Default {
                let pref = TurnMode::from_str_id(&st.last_custom_turn_mode.borrow());
                match cur.detect_available_custom_mode(pref) {
                    Some(m) => m,
                    None => {
                        super::popups::open_settings_window(&ui, 2);
                        ui.set_status_text(
                            tr(
                                en,
                                "Configure ExpressTURN / Cloudflare / Custom TURN credentials",
                                "Укажи данные ExpressTURN, Cloudflare или Custom TURN",
                            )
                            .into(),
                        );
                        return;
                    }
                }
            } else {
                *st.last_custom_turn_mode.borrow_mut() = cur.mode.as_str().to_string();
                TurnMode::Default
            };

            let mut next = cur;
            next.mode = target_mode;
            ui.set_turn_busy(true);
            let msg = if en {
                format!("Switching TURN -> {}...", target_mode.as_str())
            } else {
                format!("Переключение TURN -> {}...", target_mode.as_str())
            };
            ui.set_turn_status(msg.into());

            let tx = st.turn_tx.clone();
            std::thread::spawn(move || {
                let res = resolve_ice_servers_blocking(&next, 12);
                let _ = tx.send(TurnResolveResult {
                    settings: next,
                    result: res,
                    silent: false,
                });
            });
        });
    }
}

pub(super) fn bind_voice_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_call(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if st.voice_mesh.is_active() {
                st.voice_mesh.stop();
                flush_voice_signals(&st.voice_mesh, &st.party_store, &st.party_transport);
                st.voice_store.stop_audio();
                ui.set_status_text(
                    tr(en, "Left voice channel", "Выход из голосового канала").into(),
                );
            } else {
                let snap = st.party_store.snapshot();
                if !snap.in_room {
                    ui.set_status_text(
                        tr(
                            en,
                            "Join a Watch-Party room first",
                            "Сначала войди в комнату Пати",
                        )
                        .into(),
                    );
                    return;
                }
                if let Err(err) = st.voice_store.start_audio(false) {
                    error!("WASAPI start error: {err}");
                    let msg = if en {
                        format!("Microphone error: {err}")
                    } else {
                        format!("Ошибка микрофона: {err}")
                    };
                    ui.set_status_text(msg.into());
                    return;
                }
                let peer_ids: Vec<String> = snap
                    .peers
                    .into_iter()
                    .filter(|p| p.peer_id != snap.local_peer_id)
                    .map(|p| p.peer_id)
                    .collect();
                match st.voice_mesh.start(snap.local_peer_id, peer_ids) {
                    Ok(()) => {
                        flush_voice_signals(&st.voice_mesh, &st.party_store, &st.party_transport);
                        ui.set_status_text(
                            tr(
                                en,
                                "Connecting to P2P voice...",
                                "Подключение к P2P войсу...",
                            )
                            .into(),
                        );
                    }
                    Err(err) => {
                        st.voice_store.stop_audio();
                        error!("VoiceMesh start error: {err}");
                        let msg = if en {
                            format!("P2P voice error: {err}")
                        } else {
                            format!("Ошибка P2P войса: {err}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            }
            sync_voice_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_test(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if st.voice_mesh.is_active() {
                st.voice_mesh.stop();
                flush_voice_signals(&st.voice_mesh, &st.party_store, &st.party_transport);
                st.voice_store.stop_audio();
            }
            if st.voice_store.snapshot().loopback {
                st.voice_store.stop_audio();
                ui.set_status_text(tr(en, "Mic test stopped", "Тест микрофона остановлен").into());
            } else {
                match st.voice_store.start_audio(true) {
                    Ok(()) => ui.set_status_text(
                        tr(
                            en,
                            "Mic test (Loopback + DSP) active",
                            "Тест микрофона (Loopback + DSP) активен",
                        )
                        .into(),
                    ),
                    Err(err) => {
                        error!("WASAPI start error: {err}");
                        let msg = if en {
                            format!("Microphone error: {err}")
                        } else {
                            format!("Ошибка микрофона: {err}")
                        };
                        ui.set_status_text(msg.into());
                    }
                }
            }
            sync_voice_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_mute(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let muted = st.voice_store.toggle_mute();
            sync_voice_ui(&ui, &st);
            ui.set_status_text(if muted {
                tr(en, "Microphone muted", "Микрофон выключен").into()
            } else {
                tr(en, "Microphone unmuted", "Микрофон включён").into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_deafen(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let deaf = st.voice_store.toggle_deafen();
            sync_voice_ui(&ui, &st);
            ui.set_status_text(if deaf {
                tr(en, "Voice audio muted", "Звук войса выключен").into()
            } else {
                tr(en, "Voice audio enabled", "Звук войса включён").into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_rnnoise(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let cfg = st
                .voice_store
                .update_dsp(|d| d.rnnoise_enabled = !d.rnnoise_enabled);
            sync_voice_ui(&ui, &st);
            ui.set_status_text(if cfg.rnnoise_enabled {
                tr(en, "RNNoise denoiser enabled", "RNNoise шумодав включён").into()
            } else {
                tr(en, "RNNoise denoiser disabled", "RNNoise шумодав выключен").into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_gate(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let cfg = st
                .voice_store
                .update_dsp(|d| d.gate_enabled = !d.gate_enabled);
            sync_voice_ui(&ui, &st);
            let msg = if cfg.gate_enabled {
                if en {
                    format!("Noise Gate enabled ({:.0} dB)", cfg.gate_threshold_db)
                } else {
                    format!("Noise Gate включён ({:.0} dB)", cfg.gate_threshold_db)
                }
            } else {
                tr(en, "Noise Gate disabled", "Noise Gate выключен").to_string()
            };
            ui.set_status_text(msg.into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_step_gate_db(move |delta| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let cfg = st.voice_store.update_dsp(|d| {
                d.gate_threshold_db = (d.gate_threshold_db + delta as f32).clamp(-65.0, -15.0);
            });
            sync_voice_ui(&ui, &st);
            let msg = if en {
                format!("Noise Gate threshold: {:.0} dB", cfg.gate_threshold_db)
            } else {
                format!("Порог Noise Gate: {:.0} dB", cfg.gate_threshold_db)
            };
            ui.set_status_text(msg.into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_compressor(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let cfg = st
                .voice_store
                .update_dsp(|d| d.compressor_enabled = !d.compressor_enabled);
            sync_voice_ui(&ui, &st);
            ui.set_status_text(if cfg.compressor_enabled {
                tr(en, "Voice compressor enabled", "Компрессор речи включён").into()
            } else {
                tr(en, "Voice compressor disabled", "Компрессор речи выключен").into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_toggle_ducking(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let cfg = st
                .voice_store
                .update_dsp(|d| d.ducking_enabled = !d.ducking_enabled);
            sync_voice_ui(&ui, &st);
            ui.set_status_text(if cfg.ducking_enabled {
                tr(
                    en,
                    "Ducking (lower media on speech) enabled",
                    "Ducking (приглушение фильма при речи) включён",
                )
                .into()
            } else {
                tr(en, "Ducking disabled", "Ducking выключен").into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_select_input(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let id_str = id.to_string();
            match st.voice_store.set_input_device(id_str.clone()) {
                Ok(changed) => {
                    sync_voice_ui(&ui, &st);
                    if changed {
                        persist_app_config_now(&st);
                    }
                    let label = if id_str.is_empty() {
                        tr(en, "System Default", "системный по умолчанию")
                    } else {
                        id_str.as_str()
                    };
                    let msg = if en {
                        format!("Voice mic: {label}")
                    } else {
                        format!("Микрофон войса: {label}")
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => {
                    error!("Failed to switch voice input device: {err}");
                    sync_voice_ui(&ui, &st);
                    let msg = if en {
                        format!("Microphone error: {err}")
                    } else {
                        format!("Ошибка микрофона: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_select_output(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let id_str = id.to_string();
            match st.voice_store.set_output_device(id_str.clone()) {
                Ok(changed) => {
                    sync_voice_ui(&ui, &st);
                    if changed {
                        persist_app_config_now(&st);
                    }
                    let label = if id_str.is_empty() {
                        tr(en, "System Default", "системный по умолчанию")
                    } else {
                        id_str.as_str()
                    };
                    let msg = if en {
                        format!("Voice output: {label}")
                    } else {
                        format!("Вывод войса: {label}")
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => {
                    error!("Failed to switch voice output device: {err}");
                    sync_voice_ui(&ui, &st);
                    let msg = if en {
                        format!("Voice output error: {err}")
                    } else {
                        format!("Ошибка вывода войса: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_voice_refresh_devices(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let devs = st.voice_store.refresh_devices();
            sync_voice_ui(&ui, &st);
            let msg = if en {
                format!(
                    "Voice devices refreshed: {} in / {} out",
                    devs.inputs.len(),
                    devs.outputs.len()
                )
            } else {
                format!(
                    "Устройства войса обновлены: {} вх. / {} вых.",
                    devs.inputs.len(),
                    devs.outputs.len()
                )
            };
            ui.set_status_text(msg.into());
        });
    }
}

pub(super) fn bind_p2p_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let lang = st.config_language.clone();
        ui.on_p2p_toggle_codec(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = lang.borrow().eq_ignore_ascii_case("en");
            let next = !ui.get_p2p_hevc_10bit();
            ui.set_p2p_hevc_10bit(next);
            ui.set_status_text(if next {
                tr(
                    en,
                    "P2P stream codec: HEVC 10-bit / HDR (NVENC)",
                    "Кодек P2P-стрима: HEVC 10-bit / HDR (NVENC)",
                )
                .into()
            } else {
                tr(
                    en,
                    "P2P stream codec: H.264 Compat (NVENC)",
                    "Кодек P2P-стрима: H.264 Compat (NVENC)",
                )
                .into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let lang = st.config_language.clone();
        ui.on_p2p_toggle_multi_audio(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = lang.borrow().eq_ignore_ascii_case("en");
            let next = !ui.get_p2p_multi_audio();
            ui.set_p2p_multi_audio(next);
            ui.set_status_text(if next {
                tr(
                    en,
                    "P2P multi-audio enabled (guests pick own track)",
                    "Мульти-озвучка P2P включена (гости выбирают свою дорожку)",
                )
                .into()
            } else {
                tr(
                    en,
                    "Multi-audio disabled (shared host track)",
                    "Мульти-озвучка выключена (общая дорожка хоста)",
                )
                .into()
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_p2p_toggle_broadcast(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Host {
                stop_p2p_stream(&ui, &st, true);
                ui.set_status_text(tr(en, "P2P stream stopped", "P2P-раздача остановлена").into());
                return;
            }
            if !st.stream_store.is_active() {
                ui.set_status_text(
                    tr(
                        en,
                        "mod-p2p-stream module is disabled",
                        "Модуль mod-p2p-stream выключен",
                    )
                    .into(),
                );
                return;
            }
            let snap = st.party_store.snapshot();
            if !snap.in_room || !snap.is_host {
                ui.set_status_text(
                    tr(
                        en,
                        "Only room host can broadcast a P2P stream",
                        "Раздавать P2P-стрим может только хост в комнате",
                    )
                    .into(),
                );
                return;
            }
            let media_str = st.current_path.borrow().clone();
            if media_str.is_empty() {
                ui.set_status_text(
                    tr(
                        en,
                        "Open a local video file to stream first",
                        "Сначала открой локальный видеофайл для раздачи",
                    )
                    .into(),
                );
                return;
            }
            let media_path = PathBuf::from(&media_str);
            if !media_path.exists() {
                ui.set_status_text(
                    tr(
                        en,
                        "Local file not found on disk",
                        "Локальный файл не найден на диске",
                    )
                    .into(),
                );
                return;
            }
            if st.active_cue.borrow().is_some()
                || mod_audio::is_cue_path(&media_path)
                || ui.get_is_audio_mode()
                || has_ext(&media_path, AUDIO_EXTS)
            {
                ui.set_status_text(
                    tr(
                        en,
                        "P2P stream supports local video files only",
                        "P2P-раздача поддерживает только локальные видеофайлы",
                    )
                    .into(),
                );
                return;
            }

            let (metrics, audio_tracks) = {
                let p = st.player.lock().unwrap_or_else(|e| e.into_inner());
                (p.metrics(), p.tracks().0)
            };
            let remote_tracks: Vec<RemoteAudioTrack> = audio_tracks
                .iter()
                .map(|t| RemoteAudioTrack {
                    id: t.id,
                    label: t.label.clone(),
                })
                .collect();
            let selected_aid = audio_tracks
                .iter()
                .find(|t| t.selected)
                .or_else(|| audio_tracks.first())
                .map(|t| t.id);

            let want_multi = ui.get_p2p_multi_audio() && remote_tracks.len() > 1;
            let codec_pref = if ui.get_p2p_hevc_10bit() {
                VideoCodecPref::AutoHevc10Bit
            } else {
                VideoCodecPref::CompatH264
            };
            let title = media_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| ui.get_media_title().to_string());

            let quality = st.stream_store.quality();
            let params = HostStreamParams {
                media_path,
                title: title.clone(),
                duration: metrics.duration,
                start_sec: metrics.position,
                video_bitrate_kbps: quality.video_bitrate_kbps(),
                audio_bitrate_kbps: 192,
                max_height: quality.max_height(),
                codec_pref,
                tracks: remote_tracks,
                default_audio_track: selected_aid,
                multi_audio: want_multi,
                realtime_pacing: true,
            };

            let start_pos = params.start_sec;
            // Запускаем хост с пустым списком пиров: гости подключатся после нажатия [Принять]
            match st
                .stream_mesh
                .start_host(snap.local_peer_id, Vec::new(), params)
            {
                Ok(codec_label) => {
                    let _ = st
                        .player
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .seek_absolute(start_pos);
                    if metrics.paused {
                        st.stream_mesh.host_set_paused(true);
                    }
                    if let Ok((_, env)) = st.party_store.share_watch_session(
                        WatchShareKind::P2pStream,
                        title,
                        String::new(),
                        metrics.duration,
                        start_pos,
                        metrics.paused,
                        codec_label.clone(),
                        want_multi,
                    ) {
                        publish_room_envelope(&st, &env);
                    }
                    flush_stream_signals(&st.stream_mesh, &st.party_store, &st.party_transport);
                    sync_party_ui(&ui, &st);
                    sync_p2p_ui(&ui, &st);
                    let msg = if en {
                        format!(
                            "P2P stream started ({codec_label}{}) — invite sent",
                            if want_multi { ", multi-audio" } else { "" }
                        )
                    } else {
                        format!(
                            "P2P-раздача запущена ({codec_label}{}) — приглашение отправлено",
                            if want_multi {
                                ", мульти-озвучка"
                            } else {
                                ""
                            }
                        )
                    };
                    ui.set_status_text(msg.into());
                }
                Err(err) => {
                    error!("Failed to start P2P broadcast: {err}");
                    let msg = if en {
                        format!("P2P stream error: {err}")
                    } else {
                        format!("Ошибка P2P-стрима: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_p2p_toggle_watch(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if st.stream_mesh.is_active() && st.stream_mesh.role() == MeshRole::Guest {
                stop_p2p_stream(&ui, &st, true);
                let is_p2p_session = st
                    .party_store
                    .snapshot()
                    .active_watch_offer
                    .as_ref()
                    .is_some_and(|o| o.kind == WatchShareKind::P2pStream);
                if is_p2p_session {
                    if let Ok(Some(env)) = st.party_store.leave_watch_session() {
                        publish_room_envelope(&st, &env);
                    }
                    sync_party_ui(&ui, &st);
                }
                ui.set_status_text(
                    tr(en, "Disconnected from P2P stream", "Отключён от P2P-стрима").into(),
                );
                return;
            }
            if !st.stream_store.is_active() {
                ui.set_status_text(
                    tr(
                        en,
                        "mod-p2p-stream module is disabled",
                        "Модуль mod-p2p-stream выключен",
                    )
                    .into(),
                );
                return;
            }
            let snap = st.party_store.snapshot();
            if !snap.in_room {
                ui.set_status_text(
                    tr(
                        en,
                        "Join a Watch-Party room first",
                        "Сначала войди в комнату Пати",
                    )
                    .into(),
                );
                return;
            }
            if snap
                .active_watch_offer
                .as_ref()
                .is_some_and(|o| o.kind == WatchShareKind::P2pStream)
            {
                accept_watch_session_ui(&ui, &st);
                return;
            }
            match st.stream_mesh.start_guest(snap.local_peer_id) {
                Ok(_) => {
                    sync_p2p_ui(&ui, &st);
                    ui.set_status_text(
                        tr(
                            en,
                            "Waiting for P2P stream from host...",
                            "Ожидание P2P-стрима от хоста...",
                        )
                        .into(),
                    );
                }
                Err(err) => {
                    error!("Failed to start P2P receiver: {err}");
                    let msg = if en {
                        format!("P2P receiver error: {err}")
                    } else {
                        format!("Ошибка приёмника: {err}")
                    };
                    ui.set_status_text(msg.into());
                }
            }
        });
    }
}

pub(super) fn bind_module_handler(ui: &MainWindow, st: &AppState) {
    bind_web_handlers(ui, st);

    let ui_weak = ui.as_weak();
    let st = st.clone();
    ui.on_toggle_module(move |id| {
        let id_str = id.as_str();
        let mut mgr = st.manager.lock().unwrap_or_else(|e| e.into_inner());
        let Some(current) = mgr.is_enabled(id_str) else {
            return;
        };
        match mgr.set_enabled(id_str, !current, &st.bus) {
            Ok(now_enabled) => {
                let en = is_en(&st);
                let items = build_module_items(&mgr, en);
                drop(mgr);
                st.modules_model.set_vec(items);

                let Some(ui) = ui_weak.upgrade() else { return };
                let msg = if en {
                    format!(
                        "Module {id_str} {}",
                        if now_enabled { "enabled" } else { "disabled" }
                    )
                } else {
                    format!(
                        "Модуль {id_str} {}",
                        if now_enabled {
                            "включён"
                        } else {
                            "выключен"
                        }
                    )
                };
                ui.set_status_text(msg.into());

                match id_str {
                    "mod-library" => sync_library_ui(&ui, &st),
                    "mod-party" => {
                        if !now_enabled {
                            if st.voice_mesh.is_active() {
                                st.voice_mesh.stop();
                                st.voice_store.stop_audio();
                            }
                            if st.party_mesh.is_active() {
                                st.party_mesh.stop();
                            }
                            stop_p2p_stream(&ui, &st, false);
                            restore_own_ice_servers(&st);
                            let _ = st
                                .player
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .set_speed(1.0);
                            super::playback::sync_speed_across_windows(&ui, &st, 1.0);
                            sync_voice_ui(&ui, &st);
                        }
                        sync_party_ui(&ui, &st);
                    }
                    "mod-voice" => {
                        if !now_enabled {
                            if st.voice_mesh.is_active() {
                                st.voice_mesh.stop();
                                flush_voice_signals(
                                    &st.voice_mesh,
                                    &st.party_store,
                                    &st.party_transport,
                                );
                            }
                            st.voice_store.stop_audio();
                        }
                        sync_voice_ui(&ui, &st);
                    }
                    "mod-p2p-stream" => {
                        if !now_enabled {
                            stop_p2p_stream(&ui, &st, true);
                        } else {
                            sync_p2p_ui(&ui, &st);
                        }
                    }
                    "mod-web" => {
                        if !now_enabled {
                            web_bridge::close_web_session(&ui, &st);
                        }
                        sync_web_ui(&ui, &st);
                    }
                    _ => {}
                }
                super::search::sync_omnibox_pill(&ui, &st);
                persist_app_config_now(&st);
            }
            Err(err) => error!("Failed to toggle module {id_str}: {err}"),
        }
    });
}

fn bind_web_handlers(ui: &MainWindow, st: &AppState) {
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_adblock_quick_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut switched_on = false;
            if let Ok(mut mgr) = st.manager.try_lock() {
                if mgr.is_enabled("mod-web") == Some(false)
                    && mgr.set_enabled("mod-web", true, &st.bus).is_ok()
                {
                    let en = is_en(&st);
                    let items = build_module_items(&mgr, en);
                    drop(mgr);
                    st.modules_model.set_vec(items);
                    persist_app_config_now(&st);
                    sync_web_ui(&ui, &st);
                    switched_on = true;
                }
            }

            if switched_on {
                super::popups::open_settings_window(&ui, 0);
                return;
            }
            let same = ui.get_right_drawer_open()
                && ui.get_right_drawer_mode() == 0
                && ui.get_settings_section() == 0;
            if same {
                ui.set_right_drawer_open(false);
            } else {
                super::popups::open_settings_window(&ui, 0);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_open_app(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (url, title, broadcast) = match id.as_str() {
                "youtube" => ("https://www.youtube.com/", "YouTube", true),
                "twitch" => ("https://www.twitch.tv/", "Twitch", true),
                "netflix" => ("https://www.netflix.com/", "Netflix", true),
                other => {
                    let Some(app) = WebAppKind::from_id(other) else {
                        return;
                    };
                    (app.home_url(), app.display_name(), false)
                }
            };
            ui.set_right_drawer_open(false);
            super::search::close_omnibox(&ui, &st);
            web_bridge::open_web_url(
                &ui,
                &st,
                url,
                broadcast && !is_guest_locked(&st.party_store),
            );
            ui.set_media_title(title.into());
            sync_web_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_toggle_whitelist(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let Some(url) = st.web_store.current_url() else {
                return;
            };
            let host = web_bridge::display_host(&url);
            let now_wl = st.web_store.adblock().toggle_whitelist_host(&url);
            let _ = st.web_host.reload();
            sync_web_ui(&ui, &st);
            let msg = match (en, now_wl) {
                (true, true) => format!("AdBlock disabled for {host} (whitelisted)"),
                (true, false) => format!("AdBlock re-enabled for {host}"),
                (false, true) => format!("AdBlock отключён для {host} (белый список)"),
                (false, false) => format!("AdBlock снова активен для {host}"),
            };
            ui.set_status_text(msg.into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_reload(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if st.web_host.reload() {
                ui.set_status_text(tr(en, "Web page reloaded", "Веб-страница обновлена").into());
            } else {
                ui.set_status_text(
                    tr(en, "No active web page", "Нет открытой веб-страницы").into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_force_sync(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            web_bridge::sync_web_to_party(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_open_bookmark(move |raw_url| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let Some(url) = normalize_web_url(raw_url.as_str()) else {
                ui.set_status_text(
                    tr(en, "Invalid bookmark URL", "Некорректная ссылка закладки").into(),
                );
                return;
            };
            let broadcast =
                WebAppKind::detect_from_url(&url).is_none() && !is_guest_locked(&st.party_store);
            ui.set_right_drawer_open(false);
            super::search::close_omnibox(&ui, &st);
            web_bridge::open_web_url(&ui, &st, &url, broadcast);
            sync_web_ui(&ui, &st);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_add_bookmark(move |raw_title, raw_url| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let Some(url) = normalize_web_url(raw_url.as_str()) else {
                ui.set_status_text(
                    tr(
                        en,
                        "Invalid bookmark URL",
                        "Некорректная ссылка для закладки",
                    )
                    .into(),
                );
                return;
            };
            let clean_title: String = raw_title.trim().chars().take(48).collect();
            let final_title = if clean_title.is_empty() {
                web_bridge::display_host(&url)
            } else {
                clean_title
            };
            let key = normalize_bookmark_key(&url);
            {
                let mut list = st.web_bookmarks.borrow_mut();
                if let Some(existing) = list
                    .iter_mut()
                    .find(|b| normalize_bookmark_key(&b.url) == key)
                {
                    existing.title = final_title.clone();
                    existing.url = url;
                } else {
                    if list.len() >= 32 {
                        list.remove(0);
                    }
                    list.push(WebBookmark {
                        title: final_title.clone(),
                        url,
                    });
                }
            }
            persist_app_config_now(&st);
            sync_web_ui(&ui, &st);
            let msg = if en {
                format!("Bookmark saved: {final_title}")
            } else {
                format!("Закладка сохранена: {final_title}")
            };
            ui.set_status_text(msg.into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_remove_bookmark(move |raw_url| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let key = normalize_bookmark_key(raw_url.as_str());
            let removed = {
                let mut list = st.web_bookmarks.borrow_mut();
                let before = list.len();
                list.retain(|b| normalize_bookmark_key(&b.url) != key);
                list.len() != before
            };
            if removed {
                persist_app_config_now(&st);
                sync_web_ui(&ui, &st);
                ui.set_status_text(tr(en, "Bookmark removed", "Закладка удалена").into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_toggle_bookmark(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            let snap = st.web_store.snapshot();
            let Some(url) = snap.active_url else {
                return;
            };
            let key = normalize_bookmark_key(&url);
            let (added, label) = {
                let mut list = st.web_bookmarks.borrow_mut();
                if let Some(pos) = list
                    .iter()
                    .position(|b| normalize_bookmark_key(&b.url) == key)
                {
                    let removed = list.remove(pos);
                    (false, removed.title)
                } else {
                    let title: String = snap
                        .page_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(48).collect())
                        .unwrap_or_else(|| web_bridge::display_host(&url));
                    if list.len() >= 32 {
                        list.remove(0);
                    }
                    list.push(WebBookmark {
                        title: title.clone(),
                        url,
                    });
                    (true, title)
                }
            };
            persist_app_config_now(&st);
            sync_web_ui(&ui, &st);
            let msg = match (en, added) {
                (true, true) => format!("Bookmarked: {label}"),
                (true, false) => format!("Removed bookmark: {label}"),
                (false, true) => format!("Добавлено в закладки: {label}"),
                (false, false) => format!("Убрано из закладок: {label}"),
            };
            ui.set_status_text(msg.into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_not_ad(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            if st.web_host.mark_not_ad() {
                ui.set_status_text(
                    tr(
                        en,
                        "Ad speed-up disabled for this video",
                        "Ускорение рекламы отключено для видео",
                    )
                    .into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_close(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let en = is_en(&st);
            web_bridge::close_web_session(&ui, &st);
            if let Ok(Some(env)) = st
                .party_store
                .stop_hosted_watch_session_if_kind(WatchShareKind::WebTheater)
            {
                publish_room_envelope(&st, &env);
                sync_party_ui(&ui, &st);
            }
            sync_web_ui(&ui, &st);
            ui.set_status_text(tr(en, "Web player closed", "Веб-плеер закрыт").into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_select_blocker(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_web_busy() || st.web_store.adblock().is_lists_update_busy() {
                return;
            }
            let en = is_en(&st);
            let Some(kind) = BlockerKind::from_id(id.as_str()) else {
                return;
            };
            if kind == BlockerKind::Builtin {
                st.web_store.adblock().set_builtin();
                persist_app_config_now(&st);
                sync_web_ui(&ui, &st);
                ui.set_status_text(
                    tr(
                        en,
                        "Built-in OPVS AdBlock selected",
                        "Выбран встроенный OPVS AdBlock",
                    )
                    .into(),
                );
                return;
            }
            ui.set_web_busy(true);
            ui.set_status_text(
                tr(
                    en,
                    "Downloading AdGuard MV3 from GitHub...",
                    "Скачиваю AdGuard MV3 с GitHub...",
                )
                .into(),
            );

            let engine = st.web_store.adblock().clone();
            let tx = st.web_tx.clone();
            std::thread::spawn(move || {
                let res = engine.select_blocker_blocking(kind);
                let _ = tx.send(WebTaskResult::BlockerSelected {
                    blocker: kind,
                    result: res,
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let st = st.clone();
        ui.on_web_update_lists(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let _ = super::updates::trigger_adblock_lists_update(&ui, &st, true, false);
        });
    }
}
