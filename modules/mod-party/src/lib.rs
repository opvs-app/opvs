pub mod mesh;
pub mod protocol;
pub mod store;
pub mod transport;
pub mod turn;

use anyhow::Result;
use opvs_core::{EventBus, ModuleMeta, OpvsModule};
use tracing::info;

pub use mesh::{OutgoingPartySignal, PartyMesh};
pub use protocol::{
    ChatMessage, EncryptedEnvelope, HostModeration, IncomingRtcSignal, PartyMessage, PartyRole,
    PeerInfo, RtcChannel, RtcSignalPayload, SyncCommand, WatchSessionOffer, WatchShareKind,
};
pub use store::{
    one_way_sec, parse_invite_code, IncomingOutcome, PartyStore, PruneOutcome, RoomInvite,
    RoomSnapshot, DEFAULT_PEER_TIMEOUT_MS,
};
pub use transport::{PartyTransport, TransportStatus};
pub use turn::{
    default_ice_servers, default_stun_servers, filter_webrtc_ice_servers, resolve_ice_servers,
    resolve_ice_servers_blocking, validate_ice_servers, validate_ice_servers_json,
};

pub struct PartyModule {
    store: PartyStore,
    transport: PartyTransport,
    running: bool,
}

impl PartyModule {
    pub fn new(store: PartyStore, transport: PartyTransport) -> Self {
        Self {
            store,
            transport,
            running: false,
        }
    }
}

impl OpvsModule for PartyModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta {
            id: "mod-party",
            name: "Пати и Syncplay",
            description: "E2EE комнаты (ECDH + AES-GCM), чат, Ready-Check и Dual-Active WSS",
        }
    }

    fn start(&mut self, _bus: &EventBus) -> Result<()> {
        self.store.set_active(true);
        self.running = true;
        info!("mod-party: запущен (E2EE + Dual-Active WSS готов)");
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.transport.disconnect();
        self.store.set_active(false);
        self.running = false;
        info!("mod-party: остановлен, сокеты и ресурсы освобождены");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
    use base64::Engine as _;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn start_shared_session(host: &PartyStore, guest: &PartyStore, kind: WatchShareKind) -> String {
        let (offer, offer_env) = host
            .share_watch_session(
                kind,
                "Test Media".into(),
                "https://example.com/watch".into(),
                1200.0,
                10.0,
                false,
                String::new(),
                false,
            )
            .unwrap();
        let recv = guest.handle_incoming(&offer_env).unwrap();
        assert_eq!(recv.watch_offer_received.as_ref(), Some(&offer));
        let (_accepted, join_env) = guest.accept_watch_session(None).unwrap();
        host.handle_incoming(&join_env).unwrap();
        offer.session_id
    }

    #[test]
    fn e2ee_room_handshake_chat_and_sync_flow() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        assert!(!invite.room_key_b64.contains('/'));
        assert!(!invite.room_key_b64.contains('+'));
        assert!(!invite.room_key_b64.contains('='));

        let invite_str = format!("{}#{}", invite.room_id, invite.room_key_b64);
        let (parsed_room, parsed_key) = parse_invite_code(&invite_str).unwrap();
        let guest_hello = guest.join_room("Друг", &parsed_room, &parsed_key).unwrap();

        let out_host = host.handle_incoming(&guest_hello).unwrap();
        assert!(out_host.reply_hello);
        let out_guest = guest.handle_incoming(&host_hello).unwrap();
        assert!(out_guest.reply_hello);

        let h_snap = host.snapshot();
        let g_snap = guest.snapshot();
        assert_eq!(h_snap.peers.len(), 2);
        assert_eq!(g_snap.peers.len(), 2);
        assert_eq!(h_snap.peers[1].sas_code, g_snap.peers[1].sas_code);

        // Чат работает даже в раздельном потоке (Solo)
        let chat_env = guest.send_chat("Го смотреть фильм!").unwrap();
        host.handle_incoming(&chat_env).unwrap();
        assert!(host
            .snapshot()
            .chat
            .iter()
            .any(|m| m.text == "Го смотреть фильм!"));

        // В режиме Solo отправка Sync запрещена, пока никто не поделился
        assert!(host
            .send_sync(SyncCommand::Play {
                position: 125.5,
                seq: 0,
            })
            .is_err());

        // После «Поделиться с комнатой» + «Принять» синхра работает двусторонне
        start_shared_session(&host, &guest, WatchShareKind::SyncplayLocal);

        let sync_env = host
            .send_sync(SyncCommand::Play {
                position: 125.5,
                seq: 0,
            })
            .unwrap();
        let received = guest.handle_incoming(&sync_env).unwrap();
        assert_eq!(
            received.sync_cmd,
            Some(SyncCommand::Play {
                position: 125.5,
                seq: 1
            })
        );
    }

    #[test]
    fn legacy_standard_base64_invite_still_joins_room() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let raw_bytes = B64_URL.decode(&invite.room_key_b64).unwrap();
        let legacy_key = B64_STD.encode(raw_bytes);
        let legacy_invite = format!("{}#{}", invite.room_id, legacy_key);

        let (parsed_room, parsed_key) = parse_invite_code(&legacy_invite).unwrap();
        let guest_hello = guest.join_room("Друг", &parsed_room, &parsed_key).unwrap();

        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();
        assert_eq!(
            host.snapshot().room_fingerprint,
            guest.snapshot().room_fingerprint
        );
    }

    #[test]
    fn smart_room_solo_isolation_decline_rejoin_and_end() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();

        let (offer, offer_env) = host
            .share_watch_session(
                WatchShareKind::WebTheater,
                "YouTube Live".into(),
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                300.0,
                42.0,
                false,
                String::new(),
                false,
            )
            .unwrap();
        let out_offer = guest.handle_incoming(&offer_env).unwrap();
        assert_eq!(out_offer.watch_offer_received, Some(offer.clone()));
        assert!(guest.snapshot().pending_watch_invite.is_some());
        assert!(!guest.snapshot().is_in_shared_watch());

        // Пока гость в Solo — входящий Sync не должен перебивать его плеер
        let early_sync = host
            .send_sync(SyncCommand::Seek {
                position: 99.0,
                seq: 0,
            })
            .unwrap();
        let ignored = guest.handle_incoming(&early_sync).unwrap();
        assert!(ignored.sync_cmd.is_none());

        // Гость жмёт «Отклонить»: баннер скрыт, повторный анонс той же сессии не спамит
        assert!(guest.decline_watch_invite());
        assert!(guest.snapshot().pending_watch_invite.is_none());
        assert!(guest.snapshot().active_watch_offer.is_some());

        let repeat_offer = host
            .hosted_watch_offer_envelope(Some(50.0), Some(false))
            .unwrap();
        let repeat_out = guest.handle_incoming(&repeat_offer).unwrap();
        assert!(repeat_out.watch_offer_received.is_none());

        // Гость передумал и зашёл через карточку комнаты
        let (joined_offer, join_env) = guest.accept_watch_session(Some(&offer.session_id)).unwrap();
        assert_eq!(joined_offer.session_id, offer.session_id);
        host.handle_incoming(&join_env).unwrap();
        assert!(guest.snapshot().is_in_shared_watch());
        assert!(host
            .snapshot()
            .peers
            .iter()
            .all(|p| p.watch_session_id.as_deref() == Some(offer.session_id.as_str())));

        // Теперь Sync доходит до гостя
        let play_env = host
            .send_sync(SyncCommand::Play {
                position: 55.0,
                seq: 0,
            })
            .unwrap();
        let got_play = guest.handle_incoming(&play_env).unwrap();
        assert!(matches!(got_play.sync_cmd, Some(SyncCommand::Play { .. })));

        // Инициатор завершает общий просмотр -> гость чисто возвращается в Solo, комната жива
        let end_env = host.leave_watch_session().unwrap().unwrap();
        let ended = guest.handle_incoming(&end_env).unwrap();
        assert_eq!(
            ended.watch_session_ended.as_deref(),
            Some(offer.session_id.as_str())
        );
        assert!(!guest.snapshot().is_in_shared_watch());
        assert!(guest.snapshot().active_watch_offer.is_none());
        assert!(guest.snapshot().in_room);
    }

    #[test]
    fn host_controls_lock_blocks_guest_sync() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();

        start_shared_session(&host, &guest, WatchShareKind::SyncplayLocal);

        let lock_env = host.set_controls_locked(true).unwrap();
        guest.handle_incoming(&lock_env).unwrap();

        assert!(guest
            .send_sync(SyncCommand::Pause {
                position: 10.0,
                seq: 0
            })
            .is_err());
        assert!(guest
            .share_watch_session(
                WatchShareKind::WebTheater,
                "Blocked".into(),
                "https://example.com".into(),
                0.0,
                0.0,
                false,
                String::new(),
                false,
            )
            .is_err());
    }

    #[test]
    fn host_can_transfer_host_and_kick_peer() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();

        let guest_id = guest.snapshot().local_peer_id;
        let host_id = host.snapshot().local_peer_id;

        // Передаём права хоста гостю
        let transfer_env = host.transfer_host(&guest_id).unwrap();
        guest.handle_incoming(&transfer_env).unwrap();
        assert!(!host.snapshot().is_host);
        assert!(guest.snapshot().is_host);

        // Новый хост кикает бывшего
        let kick_env = guest.kick_peer(&host_id).unwrap();
        host.handle_incoming(&kick_env).unwrap();
        assert!(!host.snapshot().in_room);
        assert_eq!(guest.snapshot().peers.len(), 1);
    }

    #[test]
    fn targeted_rtc_signal_delivers_only_to_intended_peer() {
        let host = PartyStore::new();
        let guest_a = PartyStore::new();
        let guest_b = PartyStore::new();
        host.set_active(true);
        guest_a.set_active(true);
        guest_b.set_active(true);

        let (invite, _) = host.create_room("Хост").unwrap();
        let _ = guest_a
            .join_room("Алиса", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        let _ = guest_b
            .join_room("Боб", &invite.room_id, &invite.room_key_b64)
            .unwrap();

        let target_a = guest_a.snapshot().local_peer_id;
        let offer_env = host
            .send_rtc_signal(
                &target_a,
                RtcSignalPayload::Offer {
                    channel: RtcChannel::Voice,
                    sdp: "v=0\r\no=- 123 IN IP4 127.0.0.1".into(),
                },
            )
            .unwrap();

        let out_a = guest_a.handle_incoming(&offer_env).unwrap();
        let out_b = guest_b.handle_incoming(&offer_env).unwrap();

        assert!(out_a.rtc_signal.is_some());
        assert!(out_b.rtc_signal.is_none());
    }

    #[test]
    fn ping_pong_updates_rtt_and_one_way_compensation() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();

        assert_eq!(guest.snapshot().worst_rtt_ms, None);

        let ping_env = guest.send_ping().unwrap();
        thread::sleep(Duration::from_millis(20));
        let host_out = host.handle_incoming(&ping_env).unwrap();
        let pong_env = host_out.reply_pong.expect("хост должен ответить Pong");

        let guest_out = guest.handle_incoming(&pong_env).unwrap();
        assert!(guest_out.rtt_updated);
        let measured = guest
            .snapshot()
            .worst_rtt_ms
            .expect("RTT должен записаться");
        assert!((15..5_000).contains(&measured));

        start_shared_session(&host, &guest, WatchShareKind::SyncplayLocal);

        let sync_env = host
            .send_sync(SyncCommand::Play {
                position: 42.0,
                seq: 0,
            })
            .unwrap();
        let sync_out = guest.handle_incoming(&sync_env).unwrap();
        assert!(sync_out.sync_sender_one_way_sec > 0.0);
        assert!((one_way_sec(4000) - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn turn_config_only_from_host_and_stale_peer_pruning() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();

        let sid = start_shared_session(&host, &guest, WatchShareKind::P2pStream);

        // Гость не может рассылать TURN_CONFIG
        assert!(guest.send_turn_config(&default_ice_servers()).is_err());

        // Хост рассылает TURN_CONFIG и гость его принимает
        let expected_len = default_ice_servers().len();
        let turn_env = host.send_turn_config(&default_ice_servers()).unwrap();
        let out = guest.handle_incoming(&turn_env).unwrap();
        assert_eq!(out.turn_config.unwrap().len(), expected_len);

        // Имитация таймаута хоста через +30 секунд — заодно чистит активную watch-сессию
        let future_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + DEFAULT_PEER_TIMEOUT_MS
            + 5_000;
        let pruned = guest.prune_stale_peers_at(future_ms, DEFAULT_PEER_TIMEOUT_MS);
        assert!(pruned.host_timed_out);
        assert_eq!(pruned.removed_peer_ids.len(), 1);
        assert_eq!(pruned.watch_session_ended.as_deref(), Some(sid.as_str()));
        assert_eq!(guest.snapshot().peers.len(), 1);
        assert!(!guest.snapshot().is_in_shared_watch());
    }

    #[test]
    fn early_turn_config_buffers_until_host_hello_and_dedups_envelopes() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let _guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();

        // TURN_CONFIG прилетает ДО Hello хоста — буферизуется, не теряется
        let turn_env = host.send_turn_config(&default_ice_servers()).unwrap();
        let early_out = guest.handle_incoming(&turn_env).unwrap();
        assert!(early_out.turn_config.is_none());

        // После Hello хоста отложенный TURN_CONFIG сразу применяется
        let hello_out = guest.handle_incoming(&host_hello).unwrap();
        assert_eq!(
            hello_out.turn_config.unwrap().len(),
            default_ice_servers().len()
        );

        // Повторный конверт (например, дубль P2P + WSS) игнорируется
        let chat_env = host.send_chat("Проверка дубля").unwrap();
        guest.handle_incoming(&chat_env).unwrap();
        guest.handle_incoming(&chat_env).unwrap();
        let count = guest
            .snapshot()
            .chat
            .iter()
            .filter(|m| m.text == "Проверка дубля")
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn web_url_and_rate_sync_roundtrip() {
        let host = PartyStore::new();
        let guest = PartyStore::new();
        host.set_active(true);
        guest.set_active(true);

        let (invite, host_hello) = host.create_room("Хост").unwrap();
        let guest_hello = guest
            .join_room("Друг", &invite.room_id, &invite.room_key_b64)
            .unwrap();
        host.handle_incoming(&guest_hello).unwrap();
        guest.handle_incoming(&host_hello).unwrap();

        start_shared_session(&host, &guest, WatchShareKind::WebTheater);

        let web_env = host
            .send_sync(SyncCommand::WebUrl {
                url: "https://example.org/catalog/item/test".into(),
            })
            .unwrap();
        let web_out = guest.handle_incoming(&web_env).unwrap();
        assert_eq!(
            web_out.sync_cmd,
            Some(SyncCommand::WebUrl {
                url: "https://example.org/catalog/item/test".into(),
            })
        );
        assert!(guest
            .snapshot()
            .chat
            .iter()
            .any(|m| m.text.contains("открыл сайт:")));

        let rate_env = host
            .send_sync(SyncCommand::Rate { rate: 1.5, seq: 0 })
            .unwrap();
        let rate_out = guest.handle_incoming(&rate_env).unwrap();
        assert_eq!(
            rate_out.sync_cmd,
            Some(SyncCommand::Rate { rate: 1.5, seq: 2 })
        );
    }
}
