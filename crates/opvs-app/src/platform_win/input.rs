#![cfg(windows)]

use slint::platform::{Clipboard, Key, WindowEvent};
use slint::SharedString;
use windows::core::PCWSTR;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, SetCursor};

pub(crate) const IDC_ARROW_ID: u32 = 32512;

pub(crate) const VK_BACK: u32 = 0x08;
pub(crate) const VK_TAB: u32 = 0x09;
pub(crate) const VK_RETURN: u32 = 0x0D;
pub(crate) const VK_SHIFT: u32 = 0x10;
pub(crate) const VK_CONTROL: u32 = 0x11;
pub(crate) const VK_MENU: u32 = 0x12;
pub(crate) const VK_CAPITAL: u32 = 0x14;
pub(crate) const VK_ESCAPE: u32 = 0x1B;
pub(crate) const VK_PRIOR: u32 = 0x21;
pub(crate) const VK_NEXT: u32 = 0x22;
pub(crate) const VK_END: u32 = 0x23;
pub(crate) const VK_HOME: u32 = 0x24;
pub(crate) const VK_LEFT: u32 = 0x25;
pub(crate) const VK_UP: u32 = 0x26;
pub(crate) const VK_RIGHT: u32 = 0x27;
pub(crate) const VK_DOWN: u32 = 0x28;
pub(crate) const VK_INSERT: u32 = 0x2D;
pub(crate) const VK_DELETE: u32 = 0x2E;
pub(crate) const VK_LWIN: u32 = 0x5B;
pub(crate) const VK_RWIN: u32 = 0x5C;
pub(crate) const VK_F1: u32 = 0x70;
pub(crate) const VK_F24: u32 = 0x87;

pub(crate) const VK_A: u32 = 0x41;
pub(crate) const VK_C: u32 = 0x43;
pub(crate) const VK_V: u32 = 0x56;
pub(crate) const VK_X: u32 = 0x58;

pub(crate) fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

pub(crate) fn wheel_delta_from_wparam(wparam: usize) -> i16 {
    ((wparam >> 16) & 0xFFFF) as i16
}

pub(crate) fn is_vk_down(vk: u32) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

pub(crate) fn is_shift_down() -> bool {
    is_vk_down(VK_SHIFT)
}

pub(crate) fn is_ctrl_only_down() -> bool {
    is_vk_down(VK_CONTROL) && !is_vk_down(VK_MENU) && !is_vk_down(VK_SHIFT)
}

pub(crate) fn apply_system_cursor(cursor_id: u32) {
    let id = if cursor_id == 0 {
        IDC_ARROW_ID
    } else {
        cursor_id
    };
    unsafe {
        if let Ok(hcursor) = LoadCursorW(None, PCWSTR(id as usize as *const u16)) {
            SetCursor(Some(hcursor));
        }
    }
}

pub(crate) fn read_clipboard_text(clipboard: Clipboard) -> Option<String> {
    if clipboard != Clipboard::DefaultClipboard {
        return None;
    }
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut cb| cb.get_text().ok())
}

pub(crate) fn write_clipboard_text(text: &str, clipboard: Clipboard) {
    if clipboard != Clipboard::DefaultClipboard {
        return;
    }
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text.to_string());
    }
}

fn vk_to_special_key(vk: u32, shift_down: bool) -> Option<Key> {
    match vk {
        VK_BACK => Some(Key::Backspace),
        VK_TAB => Some(if shift_down { Key::Backtab } else { Key::Tab }),
        VK_RETURN => Some(Key::Return),
        VK_SHIFT => Some(Key::Shift),
        VK_CONTROL => Some(Key::Control),
        VK_MENU => Some(Key::Alt),
        VK_CAPITAL => Some(Key::CapsLock),
        VK_ESCAPE => Some(Key::Escape),
        VK_PRIOR => Some(Key::PageUp),
        VK_NEXT => Some(Key::PageDown),
        VK_END => Some(Key::End),
        VK_HOME => Some(Key::Home),
        VK_LEFT => Some(Key::LeftArrow),
        VK_UP => Some(Key::UpArrow),
        VK_RIGHT => Some(Key::RightArrow),
        VK_DOWN => Some(Key::DownArrow),
        VK_INSERT => Some(Key::Insert),
        VK_DELETE => Some(Key::Delete),
        VK_LWIN | VK_RWIN => Some(Key::Meta),
        vk if (VK_F1..=VK_F24).contains(&vk) => Some(match vk - VK_F1 {
            0 => Key::F1,
            1 => Key::F2,
            2 => Key::F3,
            3 => Key::F4,
            4 => Key::F5,
            5 => Key::F6,
            6 => Key::F7,
            7 => Key::F8,
            8 => Key::F9,
            9 => Key::F10,
            10 => Key::F11,
            11 => Key::F12,
            12 => Key::F13,
            13 => Key::F14,
            14 => Key::F15,
            15 => Key::F16,
            16 => Key::F17,
            17 => Key::F18,
            18 => Key::F19,
            19 => Key::F20,
            20 => Key::F21,
            21 => Key::F22,
            22 => Key::F23,
            _ => Key::F24,
        }),
        _ => None,
    }
}

fn vk_to_ctrl_shortcut_char(vk: u32) -> Option<char> {
    match vk {
        0x30..=0x39 => char::from_u32(vk),
        0x41..=0x5A => char::from_u32(vk + 32), // 'a'..='z'
        _ => None,
    }
}

fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN)
}

/// Трекер состояния клавиатуры для одного Win32-окна:
/// склеивает `WM_KEYDOWN`/`WM_CHAR`/`WM_KEYUP`, UTF-16 суррогаты и сбрасывает залипшие клавиши.
#[derive(Default)]
pub(crate) struct KeyboardState {
    pending_vk: Option<(u32, bool)>,
    suppressed_char_vk: Option<u32>,
    high_surrogate: Option<u16>,
    pressed: Vec<(u32, SharedString)>,
}

impl KeyboardState {
    /// Помечает текущий `WM_KEYDOWN` / `WM_SYSKEYDOWN` как обработанный хоткей,
    /// чтобы парный `WM_CHAR` / `WM_SYSCHAR` не ушёл в Slint и не дал системный бип.
    pub(crate) fn suppress_char_for(&mut self, vk: u32) {
        self.pending_vk = None;
        self.suppressed_char_vk = Some(vk);
    }

    pub(crate) fn take_suppressed_char(&mut self) -> bool {
        self.suppressed_char_vk.take().is_some()
    }

    fn record_pressed(&mut self, vk: u32, text: &SharedString) {
        if let Some(entry) = self.pressed.iter_mut().find(|(k, _)| *k == vk) {
            entry.1 = text.clone();
        } else {
            self.pressed.push((vk, text.clone()));
        }
    }

    pub(crate) fn on_key_down(
        &mut self,
        vk: u32,
        is_repeat: bool,
        ctrl_down: bool,
        alt_down: bool,
        shift_down: bool,
    ) -> Option<WindowEvent> {
        self.suppressed_char_vk = None;
        if let Some(key) = vk_to_special_key(vk, shift_down) {
            let text: SharedString = key.into();
            if is_modifier_vk(vk) && is_repeat {
                return None;
            }
            self.pending_vk = None;
            self.record_pressed(vk, &text);
            return Some(if is_repeat {
                WindowEvent::KeyPressRepeated { text }
            } else {
                WindowEvent::KeyPressed { text }
            });
        }

        // Ctrl+<буква/цифра> без Alt (не AltGr): WM_CHAR выдаст контрольный код < 0x20,
        // поэтому транслируем сразу здесь по физическому VK (работает на любой раскладке).
        if ctrl_down && !alt_down {
            if let Some(ch) = vk_to_ctrl_shortcut_char(vk) {
                let mut buf = [0u8; 4];
                let text = SharedString::from(ch.encode_utf8(&mut buf) as &str);
                self.pending_vk = None;
                self.record_pressed(vk, &text);
                return Some(if is_repeat {
                    WindowEvent::KeyPressRepeated { text }
                } else {
                    WindowEvent::KeyPressed { text }
                });
            }
        }

        // Обычная печатная клавиша: ждём WM_CHAR с точным символом текущей раскладки.
        self.pending_vk = Some((vk, is_repeat));
        None
    }

    pub(crate) fn on_char(&mut self, code_unit: u16, is_repeat_flag: bool) -> Option<WindowEvent> {
        // UTF-16 surrogate pair
        if (0xD800..=0xDBFF).contains(&code_unit) {
            self.high_surrogate = Some(code_unit);
            return None;
        }
        let ch = if (0xDC00..=0xDFFF).contains(&code_unit) {
            let hi = self.high_surrogate.take()?;
            let cp = 0x10000 + (((hi as u32 - 0xD800) << 10) | (code_unit as u32 - 0xDC00));
            char::from_u32(cp)?
        } else {
            self.high_surrogate = None;
            char::from_u32(code_unit as u32)?
        };

        // Управляющие коды (Return/Backspace/Tab/Escape/Ctrl+A..Z) уже обработаны в WM_KEYDOWN.
        if (ch as u32) < 0x20 || ch == '\x7F' {
            return None;
        }

        let mut buf = [0u8; 4];
        let text = SharedString::from(ch.encode_utf8(&mut buf) as &str);
        let (vk, repeat) = match self.pending_vk.take() {
            Some((vk, rep)) => (vk, rep || is_repeat_flag),
            None => (0, is_repeat_flag),
        };
        if vk != 0 {
            self.record_pressed(vk, &text);
        }

        Some(if repeat {
            WindowEvent::KeyPressRepeated { text }
        } else {
            WindowEvent::KeyPressed { text }
        })
    }

    pub(crate) fn on_key_up(&mut self, vk: u32, shift_down: bool) -> Option<WindowEvent> {
        if self.pending_vk.is_some_and(|(pvk, _)| pvk == vk) {
            self.pending_vk = None;
        }
        if self.suppressed_char_vk == Some(vk) {
            self.suppressed_char_vk = None;
        }
        if let Some(pos) = self.pressed.iter().position(|(k, _)| *k == vk) {
            let (_, text) = self.pressed.swap_remove(pos);
            return Some(WindowEvent::KeyReleased { text });
        }
        if let Some(key) = vk_to_special_key(vk, shift_down) {
            return Some(WindowEvent::KeyReleased { text: key.into() });
        }
        None
    }

    /// Освобождает все зажатые клавиши/модификаторы (при `WM_KILLFOCUS` / `Alt+Tab`).
    pub(crate) fn release_all(&mut self) -> Vec<WindowEvent> {
        self.pending_vk = None;
        self.suppressed_char_vk = None;
        self.high_surrogate = None;
        self.pressed
            .drain(..)
            .map(|(_, text)| WindowEvent::KeyReleased { text })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_keys_and_modifiers_pair_press_and_release() {
        let mut kb = KeyboardState::default();

        let down = kb.on_key_down(VK_CONTROL, false, true, false, false);
        assert!(matches!(down, Some(WindowEvent::KeyPressed { .. })));
        // Повтор модификатора игнорируется
        assert!(kb
            .on_key_down(VK_CONTROL, true, true, false, false)
            .is_none());

        let arrow = kb.on_key_down(VK_RIGHT, false, true, false, false);
        assert!(
            matches!(arrow, Some(WindowEvent::KeyPressed { text }) if text == SharedString::from(Key::RightArrow))
        );

        let released = kb.release_all();
        assert_eq!(released.len(), 2);
        assert!(released
            .iter()
            .all(|e| matches!(e, WindowEvent::KeyReleased { .. })));
    }

    #[test]
    fn printable_cyrillic_and_surrogate_pair_work_via_wm_char() {
        let mut kb = KeyboardState::default();

        assert!(kb.on_key_down(0x46, false, false, false, false).is_none());
        let ch = kb.on_char('а' as u16, false);
        assert!(matches!(ch, Some(WindowEvent::KeyPressed { text }) if text == "а"));

        let up = kb.on_key_up(0x46, false);
        assert!(matches!(up, Some(WindowEvent::KeyReleased { text }) if text == "а"));

        // Эмодзи 😀 (U+1F600 = 0xD83D + 0xDE00)
        assert!(kb.on_char(0xD83D, false).is_none());
        let emoji = kb.on_char(0xDE00, false);
        assert!(matches!(emoji, Some(WindowEvent::KeyPressed { text }) if text == "😀"));
    }

    #[test]
    fn ctrl_shortcut_emits_ascii_and_swallows_control_char() {
        let mut kb = KeyboardState::default();
        let ev = kb.on_key_down(VK_V, false, true, false, false);
        assert!(matches!(ev, Some(WindowEvent::KeyPressed { text }) if text == "v"));
        assert!(kb.on_char(0x16, false).is_none());
        let up = kb.on_key_up(VK_V, false);
        assert!(matches!(up, Some(WindowEvent::KeyReleased { text }) if text == "v"));
    }

    #[test]
    fn suppressed_hotkey_swallows_only_its_own_char_and_never_next_key() {
        let mut kb = KeyboardState::default();
        // Печатный хоткей (Space): парный WM_CHAR съедается ровно один раз
        kb.suppress_char_for(0x20);
        assert!(kb.take_suppressed_char());
        assert!(!kb.take_suppressed_char());

        // Непечатный хоткей (F1): не генерирует WM_CHAR, но при отпускании/следующей клавише флаг сбрасывается
        kb.suppress_char_for(VK_F1);
        assert!(kb.on_key_down(0x41, false, false, false, false).is_none());
        assert!(!kb.take_suppressed_char());
        let ch = kb.on_char('a' as u16, false);
        assert!(matches!(ch, Some(WindowEvent::KeyPressed { text }) if text == "a"));
    }
}
