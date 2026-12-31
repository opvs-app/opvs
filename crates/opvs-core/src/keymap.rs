use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const VK_BACK: u32 = 0x08;
pub const VK_TAB: u32 = 0x09;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_PAUSE: u32 = 0x13;
pub const VK_CAPITAL: u32 = 0x14;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_SPACE: u32 = 0x20;
pub const VK_PRIOR: u32 = 0x21;
pub const VK_NEXT: u32 = 0x22;
pub const VK_END: u32 = 0x23;
pub const VK_HOME: u32 = 0x24;
pub const VK_LEFT: u32 = 0x25;
pub const VK_UP: u32 = 0x26;
pub const VK_RIGHT: u32 = 0x27;
pub const VK_DOWN: u32 = 0x28;
pub const VK_SNAPSHOT: u32 = 0x2C;
pub const VK_INSERT: u32 = 0x2D;
pub const VK_DELETE: u32 = 0x2E;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;
pub const VK_APPS: u32 = 0x5D;
pub const VK_NUMPAD0: u32 = 0x60;
pub const VK_NUMPAD9: u32 = 0x69;
pub const VK_MULTIPLY: u32 = 0x6A;
pub const VK_ADD: u32 = 0x6B;
pub const VK_SUBTRACT: u32 = 0x6D;
pub const VK_DECIMAL: u32 = 0x6E;
pub const VK_DIVIDE: u32 = 0x6F;
pub const VK_F1: u32 = 0x70;
pub const VK_F4: u32 = 0x73;
pub const VK_F7: u32 = 0x76;
pub const VK_F12: u32 = 0x7B;
pub const VK_F24: u32 = 0x87;
pub const VK_NUMLOCK: u32 = 0x90;
pub const VK_SCROLL: u32 = 0x91;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RMENU: u32 = 0xA5;
pub const VK_BROWSER_BACK: u32 = 0xA6;
pub const VK_BROWSER_FORWARD: u32 = 0xA7;
pub const VK_BROWSER_REFRESH: u32 = 0xA8;
pub const VK_BROWSER_STOP: u32 = 0xA9;
pub const VK_BROWSER_SEARCH: u32 = 0xAA;
pub const VK_BROWSER_FAVORITES: u32 = 0xAB;
pub const VK_BROWSER_HOME: u32 = 0xAC;
pub const VK_VOLUME_MUTE: u32 = 0xAD;
pub const VK_VOLUME_DOWN: u32 = 0xAE;
pub const VK_VOLUME_UP: u32 = 0xAF;
pub const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
pub const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
pub const VK_MEDIA_STOP: u32 = 0xB2;
pub const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;
pub const VK_OEM_1: u32 = 0xBA;
pub const VK_OEM_PLUS: u32 = 0xBB;
pub const VK_OEM_COMMA: u32 = 0xBC;
pub const VK_OEM_MINUS: u32 = 0xBD;
pub const VK_OEM_PERIOD: u32 = 0xBE;
pub const VK_OEM_2: u32 = 0xBF;
pub const VK_OEM_3: u32 = 0xC0;
pub const VK_OEM_4: u32 = 0xDB;
pub const VK_OEM_5: u32 = 0xDC;
pub const VK_OEM_6: u32 = 0xDD;
pub const VK_OEM_7: u32 = 0xDE;
pub const VK_OEM_102: u32 = 0xE2;

/// Все переназначаемые действия плеера и интерфейса OPVS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HotkeyAction {
    PlayPause,
    Stop,
    SeekBackShort,
    SeekForwardShort,
    SeekBackLong,
    SeekForwardLong,
    VolumeUp,
    VolumeDown,
    Mute,
    PrevTrack,
    NextTrack,
    CycleRepeat,
    ToggleShuffle,
    SpeedReset,
    SpeedDown,
    SpeedUp,
    FramePrev,
    FrameNext,
    Fullscreen,
    SkipOpening,
    TogglePin,
    ToggleMini,
    TogglePlaylist,
    ToggleControlPanel,
    ToggleDebug,
    OpenFile,
}

impl HotkeyAction {
    pub const ALL: &'static [Self] = &[
        Self::PlayPause,
        Self::Stop,
        Self::SeekBackShort,
        Self::SeekForwardShort,
        Self::SeekBackLong,
        Self::SeekForwardLong,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::Mute,
        Self::PrevTrack,
        Self::NextTrack,
        Self::CycleRepeat,
        Self::ToggleShuffle,
        Self::SpeedReset,
        Self::SpeedDown,
        Self::SpeedUp,
        Self::FramePrev,
        Self::FrameNext,
        Self::Fullscreen,
        Self::SkipOpening,
        Self::TogglePin,
        Self::ToggleMini,
        Self::TogglePlaylist,
        Self::ToggleControlPanel,
        Self::ToggleDebug,
        Self::OpenFile,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::PlayPause => "play_pause",
            Self::Stop => "stop",
            Self::SeekBackShort => "seek_back_short",
            Self::SeekForwardShort => "seek_forward_short",
            Self::SeekBackLong => "seek_back_long",
            Self::SeekForwardLong => "seek_forward_long",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::Mute => "mute",
            Self::PrevTrack => "prev_track",
            Self::NextTrack => "next_track",
            Self::CycleRepeat => "cycle_repeat",
            Self::ToggleShuffle => "toggle_shuffle",
            Self::SpeedReset => "speed_reset",
            Self::SpeedDown => "speed_down",
            Self::SpeedUp => "speed_up",
            Self::FramePrev => "frame_prev",
            Self::FrameNext => "frame_next",
            Self::Fullscreen => "fullscreen",
            Self::SkipOpening => "skip_opening",
            Self::TogglePin => "toggle_pin",
            Self::ToggleMini => "toggle_mini",
            Self::TogglePlaylist => "toggle_playlist",
            Self::ToggleControlPanel => "toggle_control_panel",
            Self::ToggleDebug => "toggle_debug",
            Self::OpenFile => "open_file",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        let needle = raw.trim().to_ascii_lowercase();
        Self::ALL.iter().copied().find(|a| a.id() == needle)
    }

    pub const fn label(self, is_en: bool) -> &'static str {
        match (self, is_en) {
            (Self::PlayPause, true) => "Play / Pause",
            (Self::PlayPause, false) => "Пауза / Старт",
            (Self::Stop, true) => "Stop",
            (Self::Stop, false) => "Стоп",
            (Self::SeekBackShort, true) => "Seek -5s",
            (Self::SeekBackShort, false) => "Перемотка -5с",
            (Self::SeekForwardShort, true) => "Seek +5s",
            (Self::SeekForwardShort, false) => "Перемотка +5с",
            (Self::SeekBackLong, true) => "Seek -30s",
            (Self::SeekBackLong, false) => "Перемотка -30с",
            (Self::SeekForwardLong, true) => "Seek +30s",
            (Self::SeekForwardLong, false) => "Перемотка +30с",
            (Self::VolumeUp, true) => "Volume +5%",
            (Self::VolumeUp, false) => "Громкость +5%",
            (Self::VolumeDown, true) => "Volume -5%",
            (Self::VolumeDown, false) => "Громкость -5%",
            (Self::Mute, true) => "Mute",
            (Self::Mute, false) => "Выключить звук",
            (Self::PrevTrack, true) => "Previous Track",
            (Self::PrevTrack, false) => "Предыдущий трек",
            (Self::NextTrack, true) => "Next Track",
            (Self::NextTrack, false) => "Следующий трек",
            (Self::CycleRepeat, true) => "Cycle Repeat",
            (Self::CycleRepeat, false) => "Повтор (Выкл/Трек/Список)",
            (Self::ToggleShuffle, true) => "Toggle Shuffle",
            (Self::ToggleShuffle, false) => "Случайный порядок",
            (Self::SpeedReset, true) => "Speed 1.0x",
            (Self::SpeedReset, false) => "Скорость 1.0x",
            (Self::SpeedDown, true) => "Speed -0.1x",
            (Self::SpeedDown, false) => "Скорость -0.1x",
            (Self::SpeedUp, true) => "Speed +0.1x",
            (Self::SpeedUp, false) => "Скорость +0.1x",
            (Self::FramePrev, true) => "Previous Frame",
            (Self::FramePrev, false) => "Кадр назад",
            (Self::FrameNext, true) => "Next Frame",
            (Self::FrameNext, false) => "Кадр вперёд",
            (Self::Fullscreen, true) => "Fullscreen",
            (Self::Fullscreen, false) => "Полный экран",
            (Self::SkipOpening, true) => "Skip Opening (+85s)",
            (Self::SkipOpening, false) => "Пропустить опенинг (+85с)",
            (Self::TogglePin, true) => "Always on Top",
            (Self::TogglePin, false) => "Поверх всех окон",
            (Self::ToggleMini, true) => "Mini-Player",
            (Self::ToggleMini, false) => "Мини-плеер",
            (Self::TogglePlaylist, true) => "Playlist",
            (Self::TogglePlaylist, false) => "Плейлист",
            (Self::ToggleControlPanel, true) => "Control Panel (EQ/Video)",
            (Self::ToggleControlPanel, false) => "Панель управления (EQ/Видео)",
            (Self::ToggleDebug, true) => "Diagnostics & Logs",
            (Self::ToggleDebug, false) => "Дебаггер и логи",
            (Self::OpenFile, true) => "Open File",
            (Self::OpenFile, false) => "Открыть файл",
        }
    }

    pub const fn default_combo(self) -> Option<KeyCombo> {
        match self {
            Self::PlayPause => Some(KeyCombo::plain(VK_SPACE)),
            Self::Stop => None,
            Self::SeekBackShort => Some(KeyCombo::plain(VK_LEFT)),
            Self::SeekForwardShort => Some(KeyCombo::plain(VK_RIGHT)),
            Self::SeekBackLong => Some(KeyCombo::new(VK_LEFT, true, false, false)),
            Self::SeekForwardLong => Some(KeyCombo::new(VK_RIGHT, true, false, false)),
            Self::VolumeUp => Some(KeyCombo::plain(VK_UP)),
            Self::VolumeDown => Some(KeyCombo::plain(VK_DOWN)),
            Self::Mute => Some(KeyCombo::plain(b'M' as u32)),
            Self::PrevTrack => Some(KeyCombo::plain(VK_PRIOR)),
            Self::NextTrack => Some(KeyCombo::plain(VK_NEXT)),
            Self::CycleRepeat => Some(KeyCombo::plain(b'R' as u32)),
            Self::ToggleShuffle => None,
            Self::SpeedReset => Some(KeyCombo::plain(b'Z' as u32)),
            Self::SpeedDown => Some(KeyCombo::plain(b'X' as u32)),
            Self::SpeedUp => Some(KeyCombo::plain(b'C' as u32)),
            Self::FramePrev => Some(KeyCombo::plain(VK_OEM_COMMA)),
            Self::FrameNext => Some(KeyCombo::plain(VK_OEM_PERIOD)),
            Self::Fullscreen => Some(KeyCombo::plain(b'F' as u32)),
            Self::SkipOpening => Some(KeyCombo::plain(b'S' as u32)),
            Self::TogglePin => Some(KeyCombo::plain(b'T' as u32)),
            Self::ToggleMini => Some(KeyCombo::plain(b'I' as u32)),
            Self::TogglePlaylist => Some(KeyCombo::plain(b'P' as u32)),
            Self::ToggleControlPanel => Some(KeyCombo::plain(VK_F7)),
            Self::ToggleDebug => Some(KeyCombo::plain(VK_F12)),
            Self::OpenFile => Some(KeyCombo::new(b'O' as u32, true, false, false)),
        }
    }

    /// Разрешён ли автоповтор при удержании клавиши.
    pub const fn allows_repeat(self) -> bool {
        matches!(
            self,
            Self::SeekBackShort
                | Self::SeekForwardShort
                | Self::SeekBackLong
                | Self::SeekForwardLong
                | Self::VolumeUp
                | Self::VolumeDown
                | Self::SpeedDown
                | Self::SpeedUp
                | Self::FramePrev
                | Self::FrameNext
        )
    }
}

/// Комбинация физической клавиши (Win32 Virtual-Key) и модификаторов —
/// работает одинаково на любой раскладке (RU / EN / др.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCombo {
    pub vk: u32,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyCombo {
    pub const fn new(vk: u32, ctrl: bool, alt: bool, shift: bool) -> Self {
        Self {
            vk,
            ctrl,
            alt,
            shift,
        }
    }

    pub const fn plain(vk: u32) -> Self {
        Self::new(vk, false, false, false)
    }

    /// Проверяет, допустимо ли назначить эту комбинацию (отсекает голые модификаторы,
    /// системную громкость, кнопки мыши, голый Esc и Alt+F4).
    pub const fn is_valid_binding(self) -> bool {
        if !is_bindable_vk(self.vk) {
            return false;
        }
        // Голый Escape зарезервирован для отмены записи бинда и закрытия оверлеев/полноэкрана
        if self.vk == VK_ESCAPE && !self.ctrl && !self.alt && !self.shift {
            return false;
        }
        // Alt+F4 зарезервирован для закрытия окна
        if self.vk == VK_F4 && self.alt && !self.ctrl && !self.shift {
            return false;
        }
        true
    }

    /// Клавиши, безопасные для срабатывания даже при фокусе в текстовом поле
    /// (функциональные F1..F24 и аппаратные медиа-клавиши).
    pub const fn is_safe_while_typing(self) -> bool {
        (self.vk >= VK_F1 && self.vk <= VK_F24)
            || (self.vk >= VK_MEDIA_NEXT_TRACK && self.vk <= VK_MEDIA_PLAY_PAUSE)
    }

    /// Каноническая строка для сохранения в `opvs_config.json` (например `Ctrl+Left`, `Space`, `F7`).
    pub fn to_canonical_string(self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        parts.push(vk_canonical_name(self.vk));
        parts.join("+")
    }

    /// Красивая метка для кнопки-капы в UI Настроек (например `Ctrl + ←`, `PgUp`, `Num +`).
    pub fn display_label(self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        parts.push(vk_display_name(self.vk));
        parts.join(" + ")
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut key_vk: Option<u32> = None;

        for token in trimmed.split('+').map(str::trim).filter(|t| !t.is_empty()) {
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "menu" => alt = true,
                "shift" => shift = true,
                _ => {
                    if key_vk.is_some() {
                        return None;
                    }
                    key_vk = parse_vk_name(token);
                }
            }
        }

        let combo = Self::new(key_vk?, ctrl, alt, shift);
        combo.is_valid_binding().then_some(combo)
    }
}

pub const fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN | VK_LSHIFT..=VK_RMENU
    )
}

pub const fn is_volume_vk(vk: u32) -> bool {
    matches!(vk, VK_VOLUME_MUTE | VK_VOLUME_DOWN | VK_VOLUME_UP)
}

pub const fn is_media_vk(vk: u32) -> bool {
    matches!(
        vk,
        VK_MEDIA_NEXT_TRACK | VK_MEDIA_PREV_TRACK | VK_MEDIA_STOP | VK_MEDIA_PLAY_PAUSE
    )
}

pub const fn is_bindable_vk(vk: u32) -> bool {
    if vk == 0 || vk > 0xFE {
        return false;
    }
    // Кнопки мыши (0x01..=0x06) и зарезервированный 0x07
    if vk <= 0x07 {
        return false;
    }
    if is_modifier_vk(vk) || is_volume_vk(vk) {
        return false;
    }
    true
}

pub fn vk_canonical_name(vk: u32) -> String {
    match vk {
        VK_BACK => "Backspace".into(),
        VK_TAB => "Tab".into(),
        VK_RETURN => "Enter".into(),
        VK_PAUSE => "Pause".into(),
        VK_CAPITAL => "CapsLock".into(),
        VK_ESCAPE => "Escape".into(),
        VK_SPACE => "Space".into(),
        VK_PRIOR => "PageUp".into(),
        VK_NEXT => "PageDown".into(),
        VK_END => "End".into(),
        VK_HOME => "Home".into(),
        VK_LEFT => "Left".into(),
        VK_UP => "Up".into(),
        VK_RIGHT => "Right".into(),
        VK_DOWN => "Down".into(),
        VK_SNAPSHOT => "PrintScreen".into(),
        VK_INSERT => "Insert".into(),
        VK_DELETE => "Delete".into(),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        VK_APPS => "Apps".into(),
        VK_NUMPAD0..=VK_NUMPAD9 => format!("Num{}", vk - VK_NUMPAD0),
        VK_MULTIPLY => "NumMul".into(),
        VK_ADD => "NumAdd".into(),
        VK_SUBTRACT => "NumSub".into(),
        VK_DECIMAL => "NumDec".into(),
        VK_DIVIDE => "NumDiv".into(),
        VK_F1..=VK_F24 => format!("F{}", vk - VK_F1 + 1),
        VK_NUMLOCK => "NumLock".into(),
        VK_SCROLL => "ScrollLock".into(),
        VK_BROWSER_BACK => "BrowserBack".into(),
        VK_BROWSER_FORWARD => "BrowserForward".into(),
        VK_BROWSER_REFRESH => "BrowserRefresh".into(),
        VK_BROWSER_STOP => "BrowserStop".into(),
        VK_BROWSER_SEARCH => "BrowserSearch".into(),
        VK_BROWSER_FAVORITES => "BrowserFavorites".into(),
        VK_BROWSER_HOME => "BrowserHome".into(),
        VK_MEDIA_NEXT_TRACK => "MediaNext".into(),
        VK_MEDIA_PREV_TRACK => "MediaPrev".into(),
        VK_MEDIA_STOP => "MediaStop".into(),
        VK_MEDIA_PLAY_PAUSE => "MediaPlayPause".into(),
        VK_OEM_1 => "Semicolon".into(),
        VK_OEM_PLUS => "Equal".into(),
        VK_OEM_COMMA => "Comma".into(),
        VK_OEM_MINUS => "Minus".into(),
        VK_OEM_PERIOD => "Period".into(),
        VK_OEM_2 => "Slash".into(),
        VK_OEM_3 => "Grave".into(),
        VK_OEM_4 => "BracketLeft".into(),
        VK_OEM_5 => "Backslash".into(),
        VK_OEM_6 => "BracketRight".into(),
        VK_OEM_7 => "Quote".into(),
        VK_OEM_102 => "Oem102".into(),
        other => format!("VK_{other:02X}"),
    }
}

pub fn vk_display_name(vk: u32) -> String {
    match vk {
        VK_PRIOR => "PgUp".into(),
        VK_NEXT => "PgDn".into(),
        VK_LEFT => "←".into(),
        VK_UP => "↑".into(),
        VK_RIGHT => "→".into(),
        VK_DOWN => "↓".into(),
        VK_SNAPSHOT => "PrtSc".into(),
        VK_INSERT => "Ins".into(),
        VK_DELETE => "Del".into(),
        VK_APPS => "Menu".into(),
        VK_NUMPAD0..=VK_NUMPAD9 => format!("Num {}", vk - VK_NUMPAD0),
        VK_MULTIPLY => "Num *".into(),
        VK_ADD => "Num +".into(),
        VK_SUBTRACT => "Num -".into(),
        VK_DECIMAL => "Num .".into(),
        VK_DIVIDE => "Num /".into(),
        VK_OEM_1 => ";".into(),
        VK_OEM_PLUS => "=".into(),
        VK_OEM_COMMA => ",".into(),
        VK_OEM_MINUS => "-".into(),
        VK_OEM_PERIOD => ".".into(),
        VK_OEM_2 => "/".into(),
        VK_OEM_3 => "`".into(),
        VK_OEM_4 => "[".into(),
        VK_OEM_5 => "\\".into(),
        VK_OEM_6 => "]".into(),
        VK_OEM_7 => "'".into(),
        VK_OEM_102 => "<>".into(),
        other => vk_canonical_name(other),
    }
}

fn parse_vk_name(raw: &str) -> Option<u32> {
    let up = raw.trim().to_ascii_uppercase();
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_digit() || b.is_ascii_uppercase() {
            return Some(b as u32);
        }
    }
    if let Some(hex) = up.strip_prefix("VK_") {
        return u32::from_str_radix(hex, 16)
            .ok()
            .filter(|&v| is_bindable_vk(v));
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(VK_F1 + n - 1);
            }
        }
    }
    if let Some(rest) = up.strip_prefix("NUM") {
        let rest = rest.trim();
        if rest.len() == 1 {
            let b = rest.as_bytes()[0];
            if b.is_ascii_digit() {
                return Some(VK_NUMPAD0 + (b - b'0') as u32);
            }
        }
    }
    match up.as_str() {
        "BACKSPACE" | "BACK" => Some(VK_BACK),
        "TAB" => Some(VK_TAB),
        "ENTER" | "RETURN" => Some(VK_RETURN),
        "PAUSE" => Some(VK_PAUSE),
        "CAPSLOCK" => Some(VK_CAPITAL),
        "ESCAPE" | "ESC" => Some(VK_ESCAPE),
        "SPACE" => Some(VK_SPACE),
        "PAGEUP" | "PGUP" => Some(VK_PRIOR),
        "PAGEDOWN" | "PGDN" => Some(VK_NEXT),
        "END" => Some(VK_END),
        "HOME" => Some(VK_HOME),
        "LEFT" => Some(VK_LEFT),
        "UP" => Some(VK_UP),
        "RIGHT" => Some(VK_RIGHT),
        "DOWN" => Some(VK_DOWN),
        "PRINTSCREEN" | "PRTSC" => Some(VK_SNAPSHOT),
        "INSERT" | "INS" => Some(VK_INSERT),
        "DELETE" | "DEL" => Some(VK_DELETE),
        "APPS" | "MENU" => Some(VK_APPS),
        "NUMMUL" | "NUM*" => Some(VK_MULTIPLY),
        "NUMADD" | "NUM+" => Some(VK_ADD),
        "NUMSUB" | "NUM-" => Some(VK_SUBTRACT),
        "NUMDEC" | "NUM." => Some(VK_DECIMAL),
        "NUMDIV" | "NUM/" => Some(VK_DIVIDE),
        "NUMLOCK" => Some(VK_NUMLOCK),
        "SCROLLLOCK" => Some(VK_SCROLL),
        "BROWSERBACK" => Some(VK_BROWSER_BACK),
        "BROWSERFORWARD" => Some(VK_BROWSER_FORWARD),
        "BROWSERREFRESH" => Some(VK_BROWSER_REFRESH),
        "BROWSERSTOP" => Some(VK_BROWSER_STOP),
        "BROWSERSEARCH" => Some(VK_BROWSER_SEARCH),
        "BROWSERFAVORITES" => Some(VK_BROWSER_FAVORITES),
        "BROWSERHOME" => Some(VK_BROWSER_HOME),
        "MEDIANEXT" => Some(VK_MEDIA_NEXT_TRACK),
        "MEDIAPREV" => Some(VK_MEDIA_PREV_TRACK),
        "MEDIASTOP" => Some(VK_MEDIA_STOP),
        "MEDIAPLAYPAUSE" => Some(VK_MEDIA_PLAY_PAUSE),
        "SEMICOLON" | ";" => Some(VK_OEM_1),
        "EQUAL" | "=" => Some(VK_OEM_PLUS),
        "COMMA" | "," => Some(VK_OEM_COMMA),
        "MINUS" | "-" => Some(VK_OEM_MINUS),
        "PERIOD" | "." => Some(VK_OEM_PERIOD),
        "SLASH" | "/" => Some(VK_OEM_2),
        "GRAVE" | "`" => Some(VK_OEM_3),
        "BRACKETLEFT" | "[" => Some(VK_OEM_4),
        "BACKSLASH" | "\\" => Some(VK_OEM_5),
        "BRACKETRIGHT" | "]" => Some(VK_OEM_6),
        "QUOTE" | "'" => Some(VK_OEM_7),
        "OEM102" | "<>" => Some(VK_OEM_102),
        _ => None,
    }
}

/// Полная таблица горячих клавиш OPVS.
/// В `opvs_config.json` сериализуются только отличия от дефолтов (пустая строка = снятый бинд),
/// поэтому новые действия в будущих версиях автоматически получают дефолтные клавиши.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: BTreeMap<HotkeyAction, Option<KeyCombo>>,
}

impl Default for Keymap {
    fn default() -> Self {
        let mut bindings = BTreeMap::new();
        for &action in HotkeyAction::ALL {
            bindings.insert(action, action.default_combo());
        }
        Self { bindings }
    }
}

impl Keymap {
    pub fn get(&self, action: HotkeyAction) -> Option<KeyCombo> {
        self.bindings
            .get(&action)
            .copied()
            .unwrap_or_else(|| action.default_combo())
    }

    pub fn is_default(&self) -> bool {
        HotkeyAction::ALL
            .iter()
            .all(|&a| self.get(a) == a.default_combo())
    }

    pub fn reset_defaults(&mut self) {
        *self = Self::default();
    }

    /// Назначает `combo` действию `action`. Если эта комбинация уже была занята другим действием,
    /// снимает её со старого и возвращает конфликтное действие для уведомления в UI.
    pub fn bind(
        &mut self,
        action: HotkeyAction,
        combo: KeyCombo,
    ) -> Result<Option<HotkeyAction>, &'static str> {
        if !combo.is_valid_binding() {
            return Err("Key combination is reserved or unsupported");
        }
        let mut displaced = None;
        for (&other, slot) in self.bindings.iter_mut() {
            if other != action && *slot == Some(combo) {
                *slot = None;
                displaced = Some(other);
            }
        }
        self.bindings.insert(action, Some(combo));
        Ok(displaced)
    }

    pub fn unbind(&mut self, action: HotkeyAction) {
        self.bindings.insert(action, None);
    }

    /// Ищет действие, привязанное ровно к `(vk, ctrl, alt, shift)`.
    pub fn match_key(&self, vk: u32, ctrl: bool, alt: bool, shift: bool) -> Option<HotkeyAction> {
        let target = KeyCombo::new(vk, ctrl, alt, shift);
        self.bindings
            .iter()
            .find_map(|(&action, &slot)| (slot == Some(target)).then_some(action))
    }

    /// Быстрая проверка, переназначена ли явно аппаратная медиа-клавиша пользователем.
    pub fn has_custom_binding_for_vk(&self, vk: u32) -> bool {
        self.bindings
            .values()
            .any(|slot| slot.is_some_and(|c| c.vk == vk))
    }
}

impl Keymap {
    pub fn to_overrides(&self) -> BTreeMap<String, String> {
        let mut overrides = BTreeMap::new();
        for &action in HotkeyAction::ALL {
            let cur = self.get(action);
            if cur != action.default_combo() {
                let val = cur.map(KeyCombo::to_canonical_string).unwrap_or_default();
                overrides.insert(action.id().to_string(), val);
            }
        }
        overrides
    }

    pub fn from_overrides(raw: &BTreeMap<String, String>) -> Self {
        let mut map = Self::default();
        for (id, value) in raw {
            let Some(action) = HotkeyAction::from_id(id) else {
                continue;
            };
            if value.trim().is_empty() {
                map.unbind(action);
            } else if let Some(combo) = KeyCombo::parse(value) {
                let _ = map.bind(action, combo);
            }
        }
        map
    }
}

impl Serialize for Keymap {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.to_overrides().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Keymap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
        Ok(Self::from_overrides(&raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_no_duplicate_bindings() {
        let km = Keymap::default();
        assert!(km.is_default());
        let mut seen = Vec::new();
        for &action in HotkeyAction::ALL {
            if let Some(combo) = km.get(action) {
                assert!(combo.is_valid_binding(), "invalid default for {action:?}");
                assert!(!seen.contains(&combo), "duplicate default {combo:?}");
                seen.push(combo);
            }
        }
        assert_eq!(
            km.match_key(VK_SPACE, false, false, false),
            Some(HotkeyAction::PlayPause)
        );
        assert_eq!(
            km.match_key(VK_LEFT, true, false, false),
            Some(HotkeyAction::SeekBackLong)
        );
        assert_eq!(
            km.match_key(VK_F12, false, false, false),
            Some(HotkeyAction::ToggleDebug)
        );
    }

    #[test]
    fn combo_parse_and_roundtrip_cover_full_keyboard() {
        let cases = [
            KeyCombo::plain(b'K' as u32),
            KeyCombo::new(b'5' as u32, true, true, false),
            KeyCombo::new(VK_NUMPAD0 + 7, false, false, true),
            KeyCombo::plain(VK_ADD),
            KeyCombo::plain(VK_F1 + 19), // F20
            KeyCombo::plain(VK_OEM_3),
            KeyCombo::plain(VK_OEM_4),
            KeyCombo::plain(VK_MEDIA_NEXT_TRACK),
            KeyCombo::new(VK_BACK, true, false, false),
            KeyCombo::plain(0xE9), // произвольный OEM VK
        ];
        for combo in cases {
            assert!(combo.is_valid_binding());
            let s = combo.to_canonical_string();
            let parsed = KeyCombo::parse(&s).expect("roundtrip parse");
            assert_eq!(parsed, combo, "failed roundtrip for {s}");
        }

        // Запрещённые клавиши не принимаются
        assert!(!KeyCombo::plain(VK_CONTROL).is_valid_binding());
        assert!(!KeyCombo::plain(VK_VOLUME_UP).is_valid_binding());
        assert!(!KeyCombo::plain(VK_ESCAPE).is_valid_binding());
        assert!(!KeyCombo::new(VK_F4, false, true, false).is_valid_binding());
        // Escape с модификатором допустим
        assert!(KeyCombo::new(VK_ESCAPE, true, false, false).is_valid_binding());
    }

    #[test]
    fn bind_resolves_conflicts_and_json_persists_only_overrides() {
        let mut km = Keymap::default();
        let displaced = km
            .bind(HotkeyAction::Stop, KeyCombo::plain(VK_SPACE))
            .expect("valid bind");
        assert_eq!(displaced, Some(HotkeyAction::PlayPause));
        assert_eq!(km.get(HotkeyAction::PlayPause), None);
        assert_eq!(km.get(HotkeyAction::Stop), Some(KeyCombo::plain(VK_SPACE)));

        km.bind(
            HotkeyAction::PlayPause,
            KeyCombo::new(b'K' as u32, false, false, false),
        )
        .unwrap();
        km.unbind(HotkeyAction::Fullscreen);

        let overrides = km.to_overrides();
        // Дефолтные бинды (например Mute = M) не захламляют конфиг
        assert!(!overrides.contains_key("mute"));
        assert_eq!(overrides.get("stop").map(String::as_str), Some("Space"));
        assert_eq!(overrides.get("play_pause").map(String::as_str), Some("K"));
        assert_eq!(overrides.get("fullscreen").map(String::as_str), Some(""));

        let restored = Keymap::from_overrides(&overrides);
        assert_eq!(restored, km);
        assert_eq!(restored.get(HotkeyAction::Fullscreen), None);
        assert_eq!(
            restored.get(HotkeyAction::Mute),
            Some(KeyCombo::plain(b'M' as u32))
        );
    }
}
