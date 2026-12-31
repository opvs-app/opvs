use tokio::sync::broadcast;

#[derive(Clone, Debug)]
pub enum OpvsEvent {
    PlayPauseRequested,
    PlaybackStateChanged {
        playing: bool,
    },
    OpenFileRequested {
        path: String,
    },
    OpenWebRequested {
        url: String,
    },
    MediaChanged {
        title: String,
        uri: String,
        duration: f64,
        is_audio: bool,
    },
    PlaybackProgress {
        title: String,
        uri: String,
        position: f64,
        duration: f64,
        is_audio: bool,
    },
    Seeked {
        position: f64,
    },
    RoomStateChanged {
        in_room: bool,
        room_id: String,
        peer_count: usize,
    },
    ModuleToggled {
        id: String,
        enabled: bool,
    },
    StatusMessage(String),
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<OpvsEvent>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    pub fn publish(&self, event: OpvsEvent) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<OpvsEvent> {
        self.tx.subscribe()
    }
}
