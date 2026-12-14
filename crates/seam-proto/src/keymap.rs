//! Cross-platform keyboard translation between Windows Set-1 scancodes, macOS `kVK_*` virtual
//! keycodes, and USB HID Usage Page `0x07` (Keyboard/Keypad) usages.

use crate::{ModifierLayout, Os};

/// USB HID Usage Page `0x07` (Keyboard/Keypad) usage constants.
pub mod hid {
    pub const KEY_A: u16 = 0x04;
    pub const KEY_B: u16 = 0x05;
    pub const KEY_C: u16 = 0x06;
    pub const KEY_D: u16 = 0x07;
    pub const KEY_E: u16 = 0x08;
    pub const KEY_F: u16 = 0x09;
    pub const KEY_G: u16 = 0x0A;
    pub const KEY_H: u16 = 0x0B;
    pub const KEY_I: u16 = 0x0C;
    pub const KEY_J: u16 = 0x0D;
    pub const KEY_K: u16 = 0x0E;
    pub const KEY_L: u16 = 0x0F;
    pub const KEY_M: u16 = 0x10;
    pub const KEY_N: u16 = 0x11;
    pub const KEY_O: u16 = 0x12;
    pub const KEY_P: u16 = 0x13;
    pub const KEY_Q: u16 = 0x14;
    pub const KEY_R: u16 = 0x15;
    pub const KEY_S: u16 = 0x16;
    pub const KEY_T: u16 = 0x17;
    pub const KEY_U: u16 = 0x18;
    pub const KEY_V: u16 = 0x19;
    pub const KEY_W: u16 = 0x1A;
    pub const KEY_X: u16 = 0x1B;
    pub const KEY_Y: u16 = 0x1C;
    pub const KEY_Z: u16 = 0x1D;

    pub const KEY_1: u16 = 0x1E;
    pub const KEY_2: u16 = 0x1F;
    pub const KEY_3: u16 = 0x20;
    pub const KEY_4: u16 = 0x21;
    pub const KEY_5: u16 = 0x22;
    pub const KEY_6: u16 = 0x23;
    pub const KEY_7: u16 = 0x24;
    pub const KEY_8: u16 = 0x25;
    pub const KEY_9: u16 = 0x26;
    pub const KEY_0: u16 = 0x27;

    pub const KEY_ENTER: u16 = 0x28;
    pub const KEY_ESCAPE: u16 = 0x29;
    pub const KEY_BACKSPACE: u16 = 0x2A;
    pub const KEY_TAB: u16 = 0x2B;
    pub const KEY_SPACE: u16 = 0x2C;
    pub const KEY_MINUS: u16 = 0x2D;
    pub const KEY_EQUAL: u16 = 0x2E;
    pub const KEY_LEFT_BRACKET: u16 = 0x2F;
    pub const KEY_RIGHT_BRACKET: u16 = 0x30;
    pub const KEY_BACKSLASH: u16 = 0x31;
    pub const KEY_NON_US_HASH: u16 = 0x32;
    pub const KEY_SEMICOLON: u16 = 0x33;
    pub const KEY_QUOTE: u16 = 0x34;
    pub const KEY_GRAVE: u16 = 0x35;
    pub const KEY_COMMA: u16 = 0x36;
    pub const KEY_PERIOD: u16 = 0x37;
    pub const KEY_SLASH: u16 = 0x38;
    pub const KEY_CAPS_LOCK: u16 = 0x39;

    pub const KEY_F1: u16 = 0x3A;
    pub const KEY_F2: u16 = 0x3B;
    pub const KEY_F3: u16 = 0x3C;
    pub const KEY_F4: u16 = 0x3D;
    pub const KEY_F5: u16 = 0x3E;
    pub const KEY_F6: u16 = 0x3F;
    pub const KEY_F7: u16 = 0x40;
    pub const KEY_F8: u16 = 0x41;
    pub const KEY_F9: u16 = 0x42;
    pub const KEY_F10: u16 = 0x43;
    pub const KEY_F11: u16 = 0x44;
    pub const KEY_F12: u16 = 0x45;

    pub const KEY_PRINT_SCREEN: u16 = 0x46;
    pub const KEY_SCROLL_LOCK: u16 = 0x47;
    pub const KEY_PAUSE: u16 = 0x48;
    pub const KEY_INSERT: u16 = 0x49;
    pub const KEY_HOME: u16 = 0x4A;
    pub const KEY_PAGE_UP: u16 = 0x4B;
    pub const KEY_DELETE: u16 = 0x4C;
    pub const KEY_END: u16 = 0x4D;
    pub const KEY_PAGE_DOWN: u16 = 0x4E;
    pub const KEY_RIGHT_ARROW: u16 = 0x4F;
    pub const KEY_LEFT_ARROW: u16 = 0x50;
    pub const KEY_DOWN_ARROW: u16 = 0x51;
    pub const KEY_UP_ARROW: u16 = 0x52;

    pub const KEY_NUM_LOCK: u16 = 0x53;
    pub const KEY_KP_DIVIDE: u16 = 0x54;
    pub const KEY_KP_MULTIPLY: u16 = 0x55;
    pub const KEY_KP_MINUS: u16 = 0x56;
    pub const KEY_KP_PLUS: u16 = 0x57;
    pub const KEY_KP_ENTER: u16 = 0x58;
    pub const KEY_KP_1: u16 = 0x59;
    pub const KEY_KP_2: u16 = 0x5A;
    pub const KEY_KP_3: u16 = 0x5B;
    pub const KEY_KP_4: u16 = 0x5C;
    pub const KEY_KP_5: u16 = 0x5D;
    pub const KEY_KP_6: u16 = 0x5E;
    pub const KEY_KP_7: u16 = 0x5F;
    pub const KEY_KP_8: u16 = 0x60;
    pub const KEY_KP_9: u16 = 0x61;
    pub const KEY_KP_0: u16 = 0x62;
    pub const KEY_KP_DECIMAL: u16 = 0x63;

    /// ISO key next to Left Shift (`\ |` on UK/ISO, `§ ±` on Apple ISO).
    pub const KEY_NON_US_BACKSLASH: u16 = 0x64;
    /// Context Menu / Application key.
    pub const KEY_APPLICATION: u16 = 0x65;
    pub const KEY_KP_EQUAL: u16 = 0x67;

    pub const KEY_F13: u16 = 0x68;
    pub const KEY_F14: u16 = 0x69;
    pub const KEY_F15: u16 = 0x6A;
    pub const KEY_F16: u16 = 0x6B;
    pub const KEY_F17: u16 = 0x6C;
    pub const KEY_F18: u16 = 0x6D;
    pub const KEY_F19: u16 = 0x6E;
    pub const KEY_F20: u16 = 0x6F;
    pub const KEY_F21: u16 = 0x70;
    pub const KEY_F22: u16 = 0x71;
    pub const KEY_F23: u16 = 0x72;
    pub const KEY_F24: u16 = 0x73;

    pub const KEY_MUTE: u16 = 0x7F;
    pub const KEY_VOLUME_UP: u16 = 0x80;
    pub const KEY_VOLUME_DOWN: u16 = 0x81;

    pub const KEY_KP_COMMA: u16 = 0x85;
    /// JIS Ro (`_ \`) / Brazilian ABNT C1.
    pub const KEY_INTERNATIONAL1: u16 = 0x87;
    /// JIS Katakana / Hiragana.
    pub const KEY_INTERNATIONAL2: u16 = 0x88;
    /// JIS Yen (`¥ |`).
    pub const KEY_INTERNATIONAL3: u16 = 0x89;
    /// JIS Henkan (Convert).
    pub const KEY_INTERNATIONAL4: u16 = 0x8A;
    /// JIS Muhenkan (Non-Convert).
    pub const KEY_INTERNATIONAL5: u16 = 0x8B;
    /// JIS Kana / Korean Hangul.
    pub const KEY_LANG1: u16 = 0x90;
    /// JIS Eisu / Korean Hanja.
    pub const KEY_LANG2: u16 = 0x91;

    pub const KEY_LEFT_CONTROL: u16 = 0xE0;
    pub const KEY_LEFT_SHIFT: u16 = 0xE1;
    pub const KEY_LEFT_ALT: u16 = 0xE2;
    pub const KEY_LEFT_GUI: u16 = 0xE3;
    pub const KEY_RIGHT_CONTROL: u16 = 0xE4;
    pub const KEY_RIGHT_SHIFT: u16 = 0xE5;
    pub const KEY_RIGHT_ALT: u16 = 0xE6;
    pub const KEY_RIGHT_GUI: u16 = 0xE7;
}

/// Windows Set-1 keyboard scancode as delivered by `WH_KEYBOARD_LL` (`KBDLLHOOKSTRUCT::scanCode`
/// plus `LLKHF_EXTENDED`) and accepted by `SendInput` (`KEYBDINPUT::wScan` plus
/// `KEYEVENTF_EXTENDEDKEY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinScancode {
    pub code: u16,
    pub extended: bool,
}

impl WinScancode {
    pub const fn new(code: u16, extended: bool) -> Self {
        Self { code, extended }
    }

    pub const fn standard(code: u16) -> Self {
        Self {
            code,
            extended: false,
        }
    }

    pub const fn extended(code: u16) -> Self {
        Self {
            code,
            extended: true,
        }
    }

    /// Unpack a 16-bit Set-1 scancode (`0xE0xx` -> extended, `0xE11D` -> Pause `(0x45, false)`).
    pub const fn from_packed(vsc: u16) -> Self {
        if vsc == 0xE11D {
            Self::standard(0x45)
        } else if (vsc & 0xFF00) == 0xE000 {
            Self::extended(vsc & 0x00FF)
        } else {
            Self::standard(vsc & 0x00FF)
        }
    }

    /// Pack into a 16-bit Set-1 scancode (`0xE000 | code` when extended).
    pub const fn to_packed(self) -> u16 {
        if self.extended {
            0xE000 | (self.code & 0x00FF)
        } else {
            self.code & 0x00FF
        }
    }
}

/// Canonical bijective mapping table between Windows Set-1 scancodes and USB HID Page `0x07`.
///
/// Notes on Windows `WH_KEYBOARD_LL` / `SendInput` conventions:
/// - NumLock is `(0x45, true)` (E0-extended in Windows hooks & SendInput).
/// - Pause is `(0x45, false)` (non-extended in `WH_KEYBOARD_LL`; `0xE11D` and Ctrl+Break `(0x46, true)`
///   are also decoded to `KEY_PAUSE`).
/// - PrintScreen is `(0x37, true)` (Alt+SysRq `(0x54, false)` is also decoded to `KEY_PRINT_SCREEN`).
/// - Right Shift is `(0x36, false)` (`(0x36, true)` is also decoded defensively to `KEY_RIGHT_SHIFT`).
pub const WIN_HID_TABLE: &[(WinScancode, u16)] = &[
    // Row 0: Esc, digits, -, =, Backspace
    (WinScancode::standard(0x01), hid::KEY_ESCAPE),
    (WinScancode::standard(0x02), hid::KEY_1),
    (WinScancode::standard(0x03), hid::KEY_2),
    (WinScancode::standard(0x04), hid::KEY_3),
    (WinScancode::standard(0x05), hid::KEY_4),
    (WinScancode::standard(0x06), hid::KEY_5),
    (WinScancode::standard(0x07), hid::KEY_6),
    (WinScancode::standard(0x08), hid::KEY_7),
    (WinScancode::standard(0x09), hid::KEY_8),
    (WinScancode::standard(0x0A), hid::KEY_9),
    (WinScancode::standard(0x0B), hid::KEY_0),
    (WinScancode::standard(0x0C), hid::KEY_MINUS),
    (WinScancode::standard(0x0D), hid::KEY_EQUAL),
    (WinScancode::standard(0x0E), hid::KEY_BACKSPACE),
    // Row 1: Tab, Q..P, [, ], Enter
    (WinScancode::standard(0x0F), hid::KEY_TAB),
    (WinScancode::standard(0x10), hid::KEY_Q),
    (WinScancode::standard(0x11), hid::KEY_W),
    (WinScancode::standard(0x12), hid::KEY_E),
    (WinScancode::standard(0x13), hid::KEY_R),
    (WinScancode::standard(0x14), hid::KEY_T),
    (WinScancode::standard(0x15), hid::KEY_Y),
    (WinScancode::standard(0x16), hid::KEY_U),
    (WinScancode::standard(0x17), hid::KEY_I),
    (WinScancode::standard(0x18), hid::KEY_O),
    (WinScancode::standard(0x19), hid::KEY_P),
    (WinScancode::standard(0x1A), hid::KEY_LEFT_BRACKET),
    (WinScancode::standard(0x1B), hid::KEY_RIGHT_BRACKET),
    (WinScancode::standard(0x1C), hid::KEY_ENTER),
    // Row 2: LCtrl, A..L, ;, ', `, LShift, \
    (WinScancode::standard(0x1D), hid::KEY_LEFT_CONTROL),
    (WinScancode::standard(0x1E), hid::KEY_A),
    (WinScancode::standard(0x1F), hid::KEY_S),
    (WinScancode::standard(0x20), hid::KEY_D),
    (WinScancode::standard(0x21), hid::KEY_F),
    (WinScancode::standard(0x22), hid::KEY_G),
    (WinScancode::standard(0x23), hid::KEY_H),
    (WinScancode::standard(0x24), hid::KEY_J),
    (WinScancode::standard(0x25), hid::KEY_K),
    (WinScancode::standard(0x26), hid::KEY_L),
    (WinScancode::standard(0x27), hid::KEY_SEMICOLON),
    (WinScancode::standard(0x28), hid::KEY_QUOTE),
    (WinScancode::standard(0x29), hid::KEY_GRAVE),
    (WinScancode::standard(0x2A), hid::KEY_LEFT_SHIFT),
    (WinScancode::standard(0x2B), hid::KEY_BACKSLASH),
    // Row 3: Z..M, ,, ., /, RShift, Kp*, LAlt, Space, CapsLock
    (WinScancode::standard(0x2C), hid::KEY_Z),
    (WinScancode::standard(0x2D), hid::KEY_X),
    (WinScancode::standard(0x2E), hid::KEY_C),
    (WinScancode::standard(0x2F), hid::KEY_V),
    (WinScancode::standard(0x30), hid::KEY_B),
    (WinScancode::standard(0x31), hid::KEY_N),
    (WinScancode::standard(0x32), hid::KEY_M),
    (WinScancode::standard(0x33), hid::KEY_COMMA),
    (WinScancode::standard(0x34), hid::KEY_PERIOD),
    (WinScancode::standard(0x35), hid::KEY_SLASH),
    (WinScancode::standard(0x36), hid::KEY_RIGHT_SHIFT),
    (WinScancode::standard(0x37), hid::KEY_KP_MULTIPLY),
    (WinScancode::standard(0x38), hid::KEY_LEFT_ALT),
    (WinScancode::standard(0x39), hid::KEY_SPACE),
    (WinScancode::standard(0x3A), hid::KEY_CAPS_LOCK),
    // Function keys F1..F10
    (WinScancode::standard(0x3B), hid::KEY_F1),
    (WinScancode::standard(0x3C), hid::KEY_F2),
    (WinScancode::standard(0x3D), hid::KEY_F3),
    (WinScancode::standard(0x3E), hid::KEY_F4),
    (WinScancode::standard(0x3F), hid::KEY_F5),
    (WinScancode::standard(0x40), hid::KEY_F6),
    (WinScancode::standard(0x41), hid::KEY_F7),
    (WinScancode::standard(0x42), hid::KEY_F8),
    (WinScancode::standard(0x43), hid::KEY_F9),
    (WinScancode::standard(0x44), hid::KEY_F10),
    // Pause / ScrollLock / Numpad
    (WinScancode::standard(0x45), hid::KEY_PAUSE),
    (WinScancode::standard(0x46), hid::KEY_SCROLL_LOCK),
    (WinScancode::standard(0x47), hid::KEY_KP_7),
    (WinScancode::standard(0x48), hid::KEY_KP_8),
    (WinScancode::standard(0x49), hid::KEY_KP_9),
    (WinScancode::standard(0x4A), hid::KEY_KP_MINUS),
    (WinScancode::standard(0x4B), hid::KEY_KP_4),
    (WinScancode::standard(0x4C), hid::KEY_KP_5),
    (WinScancode::standard(0x4D), hid::KEY_KP_6),
    (WinScancode::standard(0x4E), hid::KEY_KP_PLUS),
    (WinScancode::standard(0x4F), hid::KEY_KP_1),
    (WinScancode::standard(0x50), hid::KEY_KP_2),
    (WinScancode::standard(0x51), hid::KEY_KP_3),
    (WinScancode::standard(0x52), hid::KEY_KP_0),
    (WinScancode::standard(0x53), hid::KEY_KP_DECIMAL),
    // ISO key, F11, F12, KpEqual
    (WinScancode::standard(0x56), hid::KEY_NON_US_BACKSLASH),
    (WinScancode::standard(0x57), hid::KEY_F11),
    (WinScancode::standard(0x58), hid::KEY_F12),
    (WinScancode::standard(0x59), hid::KEY_KP_EQUAL),
    // F13..F24
    (WinScancode::standard(0x64), hid::KEY_F13),
    (WinScancode::standard(0x65), hid::KEY_F14),
    (WinScancode::standard(0x66), hid::KEY_F15),
    (WinScancode::standard(0x67), hid::KEY_F16),
    (WinScancode::standard(0x68), hid::KEY_F17),
    (WinScancode::standard(0x69), hid::KEY_F18),
    (WinScancode::standard(0x6A), hid::KEY_F19),
    (WinScancode::standard(0x6B), hid::KEY_F20),
    (WinScancode::standard(0x6C), hid::KEY_F21),
    (WinScancode::standard(0x6D), hid::KEY_F22),
    (WinScancode::standard(0x6E), hid::KEY_F23),
    (WinScancode::standard(0x76), hid::KEY_F24),
    // JIS / International / Korean
    (WinScancode::standard(0x70), hid::KEY_INTERNATIONAL2),
    (WinScancode::standard(0x71), hid::KEY_LANG2),
    (WinScancode::standard(0x72), hid::KEY_LANG1),
    (WinScancode::standard(0x73), hid::KEY_INTERNATIONAL1),
    (WinScancode::standard(0x79), hid::KEY_INTERNATIONAL4),
    (WinScancode::standard(0x7B), hid::KEY_INTERNATIONAL5),
    (WinScancode::standard(0x7D), hid::KEY_INTERNATIONAL3),
    (WinScancode::standard(0x7E), hid::KEY_KP_COMMA),
    // E0-extended keys
    (WinScancode::extended(0x1C), hid::KEY_KP_ENTER),
    (WinScancode::extended(0x1D), hid::KEY_RIGHT_CONTROL),
    (WinScancode::extended(0x20), hid::KEY_MUTE),
    (WinScancode::extended(0x2E), hid::KEY_VOLUME_DOWN),
    (WinScancode::extended(0x30), hid::KEY_VOLUME_UP),
    (WinScancode::extended(0x35), hid::KEY_KP_DIVIDE),
    (WinScancode::extended(0x37), hid::KEY_PRINT_SCREEN),
    (WinScancode::extended(0x38), hid::KEY_RIGHT_ALT),
    (WinScancode::extended(0x45), hid::KEY_NUM_LOCK),
    (WinScancode::extended(0x47), hid::KEY_HOME),
    (WinScancode::extended(0x48), hid::KEY_UP_ARROW),
    (WinScancode::extended(0x49), hid::KEY_PAGE_UP),
    (WinScancode::extended(0x4B), hid::KEY_LEFT_ARROW),
    (WinScancode::extended(0x4D), hid::KEY_RIGHT_ARROW),
    (WinScancode::extended(0x4F), hid::KEY_END),
    (WinScancode::extended(0x50), hid::KEY_DOWN_ARROW),
    (WinScancode::extended(0x51), hid::KEY_PAGE_DOWN),
    (WinScancode::extended(0x52), hid::KEY_INSERT),
    (WinScancode::extended(0x53), hid::KEY_DELETE),
    (WinScancode::extended(0x5B), hid::KEY_LEFT_GUI),
    (WinScancode::extended(0x5C), hid::KEY_RIGHT_GUI),
    (WinScancode::extended(0x5D), hid::KEY_APPLICATION),
];

/// Canonical bijective mapping table between macOS `kVK_*` virtual keycodes and USB HID Page `0x07`.
pub const MAC_HID_TABLE: &[(u16, u16)] = &[
    // ANSI letters & symbols + ISO section
    (0x00, hid::KEY_A),                // kVK_ANSI_A
    (0x01, hid::KEY_S),                // kVK_ANSI_S
    (0x02, hid::KEY_D),                // kVK_ANSI_D
    (0x03, hid::KEY_F),                // kVK_ANSI_F
    (0x04, hid::KEY_H),                // kVK_ANSI_H
    (0x05, hid::KEY_G),                // kVK_ANSI_G
    (0x06, hid::KEY_Z),                // kVK_ANSI_Z
    (0x07, hid::KEY_X),                // kVK_ANSI_X
    (0x08, hid::KEY_C),                // kVK_ANSI_C
    (0x09, hid::KEY_V),                // kVK_ANSI_V
    (0x0A, hid::KEY_NON_US_BACKSLASH), // kVK_ISO_Section
    (0x0B, hid::KEY_B),                // kVK_ANSI_B
    (0x0C, hid::KEY_Q),                // kVK_ANSI_Q
    (0x0D, hid::KEY_W),                // kVK_ANSI_W
    (0x0E, hid::KEY_E),                // kVK_ANSI_E
    (0x0F, hid::KEY_R),                // kVK_ANSI_R
    (0x10, hid::KEY_Y),                // kVK_ANSI_Y
    (0x11, hid::KEY_T),                // kVK_ANSI_T
    (0x12, hid::KEY_1),                // kVK_ANSI_1
    (0x13, hid::KEY_2),                // kVK_ANSI_2
    (0x14, hid::KEY_3),                // kVK_ANSI_3
    (0x15, hid::KEY_4),                // kVK_ANSI_4
    (0x16, hid::KEY_6),                // kVK_ANSI_6
    (0x17, hid::KEY_5),                // kVK_ANSI_5
    (0x18, hid::KEY_EQUAL),            // kVK_ANSI_Equal
    (0x19, hid::KEY_9),                // kVK_ANSI_9
    (0x1A, hid::KEY_7),                // kVK_ANSI_7
    (0x1B, hid::KEY_MINUS),            // kVK_ANSI_Minus
    (0x1C, hid::KEY_8),                // kVK_ANSI_8
    (0x1D, hid::KEY_0),                // kVK_ANSI_0
    (0x1E, hid::KEY_RIGHT_BRACKET),    // kVK_ANSI_RightBracket
    (0x1F, hid::KEY_O),                // kVK_ANSI_O
    (0x20, hid::KEY_U),                // kVK_ANSI_U
    (0x21, hid::KEY_LEFT_BRACKET),     // kVK_ANSI_LeftBracket
    (0x22, hid::KEY_I),                // kVK_ANSI_I
    (0x23, hid::KEY_P),                // kVK_ANSI_P
    (0x24, hid::KEY_ENTER),            // kVK_Return
    (0x25, hid::KEY_L),                // kVK_ANSI_L
    (0x26, hid::KEY_J),                // kVK_ANSI_J
    (0x27, hid::KEY_QUOTE),            // kVK_ANSI_Quote
    (0x28, hid::KEY_K),                // kVK_ANSI_K
    (0x29, hid::KEY_SEMICOLON),        // kVK_ANSI_Semicolon
    (0x2A, hid::KEY_BACKSLASH),        // kVK_ANSI_Backslash
    (0x2B, hid::KEY_COMMA),            // kVK_ANSI_Comma
    (0x2C, hid::KEY_SLASH),            // kVK_ANSI_Slash
    (0x2D, hid::KEY_N),                // kVK_ANSI_N
    (0x2E, hid::KEY_M),                // kVK_ANSI_M
    (0x2F, hid::KEY_PERIOD),           // kVK_ANSI_Period
    (0x30, hid::KEY_TAB),              // kVK_Tab
    (0x31, hid::KEY_SPACE),            // kVK_Space
    (0x32, hid::KEY_GRAVE),            // kVK_ANSI_Grave
    (0x33, hid::KEY_BACKSPACE),        // kVK_Delete (Backspace)
    (0x35, hid::KEY_ESCAPE),           // kVK_Escape
    // Modifiers & CapsLock
    (0x36, hid::KEY_RIGHT_GUI),     // kVK_RightCommand
    (0x37, hid::KEY_LEFT_GUI),      // kVK_Command
    (0x38, hid::KEY_LEFT_SHIFT),    // kVK_Shift
    (0x39, hid::KEY_CAPS_LOCK),     // kVK_CapsLock
    (0x3A, hid::KEY_LEFT_ALT),      // kVK_Option
    (0x3B, hid::KEY_LEFT_CONTROL),  // kVK_Control
    (0x3C, hid::KEY_RIGHT_SHIFT),   // kVK_RightShift
    (0x3D, hid::KEY_RIGHT_ALT),     // kVK_RightOption
    (0x3E, hid::KEY_RIGHT_CONTROL), // kVK_RightControl
    // Keypad & Volume
    (0x40, hid::KEY_F17),         // kVK_F17
    (0x41, hid::KEY_KP_DECIMAL),  // kVK_ANSI_KeypadDecimal
    (0x43, hid::KEY_KP_MULTIPLY), // kVK_ANSI_KeypadMultiply
    (0x45, hid::KEY_KP_PLUS),     // kVK_ANSI_KeypadPlus
    (0x47, hid::KEY_NUM_LOCK),    // kVK_ANSI_KeypadClear
    (0x48, hid::KEY_VOLUME_UP),   // kVK_VolumeUp
    (0x49, hid::KEY_VOLUME_DOWN), // kVK_VolumeDown
    (0x4A, hid::KEY_MUTE),        // kVK_Mute
    (0x4B, hid::KEY_KP_DIVIDE),   // kVK_ANSI_KeypadDivide
    (0x4C, hid::KEY_KP_ENTER),    // kVK_ANSI_KeypadEnter
    (0x4E, hid::KEY_KP_MINUS),    // kVK_ANSI_KeypadMinus
    (0x4F, hid::KEY_F18),         // kVK_F18
    (0x50, hid::KEY_F19),         // kVK_F19
    (0x51, hid::KEY_KP_EQUAL),    // kVK_ANSI_KeypadEquals
    (0x52, hid::KEY_KP_0),        // kVK_ANSI_Keypad0
    (0x53, hid::KEY_KP_1),        // kVK_ANSI_Keypad1
    (0x54, hid::KEY_KP_2),        // kVK_ANSI_Keypad2
    (0x55, hid::KEY_KP_3),        // kVK_ANSI_Keypad3
    (0x56, hid::KEY_KP_4),        // kVK_ANSI_Keypad4
    (0x57, hid::KEY_KP_5),        // kVK_ANSI_Keypad5
    (0x58, hid::KEY_KP_6),        // kVK_ANSI_Keypad6
    (0x59, hid::KEY_KP_7),        // kVK_ANSI_Keypad7
    (0x5A, hid::KEY_F20),         // kVK_F20
    (0x5B, hid::KEY_KP_8),        // kVK_ANSI_Keypad8
    (0x5C, hid::KEY_KP_9),        // kVK_ANSI_Keypad9
    // JIS keys
    (0x5D, hid::KEY_INTERNATIONAL3), // kVK_JIS_Yen
    (0x5E, hid::KEY_INTERNATIONAL1), // kVK_JIS_Underscore
    (0x5F, hid::KEY_KP_COMMA),       // kVK_JIS_KeypadComma
    // Function keys F1..F16 + JIS Eisu/Kana + Application
    (0x60, hid::KEY_F5),          // kVK_F5
    (0x61, hid::KEY_F6),          // kVK_F6
    (0x62, hid::KEY_F7),          // kVK_F7
    (0x63, hid::KEY_F3),          // kVK_F3
    (0x64, hid::KEY_F8),          // kVK_F8
    (0x65, hid::KEY_F9),          // kVK_F9
    (0x66, hid::KEY_LANG2),       // kVK_JIS_Eisu
    (0x67, hid::KEY_F11),         // kVK_F11
    (0x68, hid::KEY_LANG1),       // kVK_JIS_Kana
    (0x69, hid::KEY_F13),         // kVK_F13
    (0x6A, hid::KEY_F16),         // kVK_F16
    (0x6B, hid::KEY_F14),         // kVK_F14
    (0x6D, hid::KEY_F10),         // kVK_F10
    (0x6E, hid::KEY_APPLICATION), // ContextMenu / Menu on PC USB keyboards
    (0x6F, hid::KEY_F12),         // kVK_F12
    (0x71, hid::KEY_F15),         // kVK_F15
    // Navigation & editing
    (0x72, hid::KEY_INSERT),      // kVK_Help (USB Insert on macOS)
    (0x73, hid::KEY_HOME),        // kVK_Home
    (0x74, hid::KEY_PAGE_UP),     // kVK_PageUp
    (0x75, hid::KEY_DELETE),      // kVK_ForwardDelete
    (0x76, hid::KEY_F4),          // kVK_F4
    (0x77, hid::KEY_END),         // kVK_End
    (0x78, hid::KEY_F2),          // kVK_F2
    (0x79, hid::KEY_PAGE_DOWN),   // kVK_PageDown
    (0x7A, hid::KEY_F1),          // kVK_F1
    (0x7B, hid::KEY_LEFT_ARROW),  // kVK_LeftArrow
    (0x7C, hid::KEY_RIGHT_ARROW), // kVK_RightArrow
    (0x7D, hid::KEY_DOWN_ARROW),  // kVK_DownArrow
    (0x7E, hid::KEY_UP_ARROW),    // kVK_UpArrow
];

/// Convert a Windows Set-1 scancode (`WH_KEYBOARD_LL` `scanCode` + `LLKHF_EXTENDED`) to a USB HID
/// Usage Page `0x07` code.
pub fn win_scancode_to_hid(scancode: WinScancode) -> Option<u16> {
    // Handle non-canonical Windows aliases first.
    match (scancode.code, scancode.extended) {
        // Alt+PrintScreen produces SysRq (0x54, non-extended).
        (0x54, false) => return Some(hid::KEY_PRINT_SCREEN),
        // Some drivers/hooks report Right Shift with LLKHF_EXTENDED set.
        (0x36, true) => return Some(hid::KEY_RIGHT_SHIFT),
        // Ctrl+Break (E0 46) and raw E1-prefixed Pause (0xE11D).
        (0x46, true) | (0xE11D, false) => return Some(hid::KEY_PAUSE),
        _ => {}
    }

    WIN_HID_TABLE
        .iter()
        .find_map(|&(sc, usage)| (sc == scancode).then_some(usage))
}

/// Convert a USB HID Usage Page `0x07` code to a Windows Set-1 scancode for `SendInput`.
pub fn hid_to_win_scancode(usage: u16) -> Option<WinScancode> {
    // ISO Non-US Hash shares Set-1 scancode 0x2B with Backslash on Windows layouts.
    if usage == hid::KEY_NON_US_HASH {
        return Some(WinScancode::standard(0x2B));
    }
    WIN_HID_TABLE
        .iter()
        .find_map(|&(sc, h)| (h == usage).then_some(sc))
}

/// Convert a macOS `kVK_*` virtual keycode to a USB HID Usage Page `0x07` code.
pub fn mac_keycode_to_hid(keycode: u16) -> Option<u16> {
    MAC_HID_TABLE
        .iter()
        .find_map(|&(vk, usage)| (vk == keycode).then_some(usage))
}

/// Convert a USB HID Usage Page `0x07` code to a macOS `kVK_*` virtual keycode.
pub fn hid_to_mac_keycode(usage: u16) -> Option<u16> {
    // ISO Non-US Hash maps to kVK_ANSI_Backslash (0x2A) on ISO keyboards.
    if usage == hid::KEY_NON_US_HASH {
        return Some(0x2A);
    }
    MAC_HID_TABLE
        .iter()
        .find_map(|&(vk, h)| (h == usage).then_some(vk))
}

/// Swap HID Control (`0xE0` / `0xE4`) with HID GUI / Command (`0xE3` / `0xE7`).
///
/// This is an involution: `swap_cmd_ctrl(swap_cmd_ctrl(u)) == u` for all `u`.
#[inline]
pub const fn swap_cmd_ctrl(usage: u16) -> u16 {
    match usage {
        hid::KEY_LEFT_CONTROL => hid::KEY_LEFT_GUI,
        hid::KEY_LEFT_GUI => hid::KEY_LEFT_CONTROL,
        hid::KEY_RIGHT_CONTROL => hid::KEY_RIGHT_GUI,
        hid::KEY_RIGHT_GUI => hid::KEY_RIGHT_CONTROL,
        other => other,
    }
}

/// Swap HID Alt/Option (`0xE2` / `0xE6`) with HID GUI/Win/Command (`0xE3` / `0xE7`) for
/// positional bottom-row alignment between Windows (`Ctrl · Win · Alt`) and macOS
/// (`Control · Option · Command`). Control stays Control on both sides.
///
/// This is an involution: `swap_alt_gui(swap_alt_gui(u)) == u` for all `u`, so Windows → macOS
/// and macOS → Windows are exact inverses of one another.
#[inline]
pub const fn swap_alt_gui(usage: u16) -> u16 {
    match usage {
        hid::KEY_LEFT_ALT => hid::KEY_LEFT_GUI,
        hid::KEY_LEFT_GUI => hid::KEY_LEFT_ALT,
        hid::KEY_RIGHT_ALT => hid::KEY_RIGHT_GUI,
        hid::KEY_RIGHT_GUI => hid::KEY_RIGHT_ALT,
        other => other,
    }
}

/// Returns `true` when `swap_cmd_ctrl` should be applied for input travelling from `source_os`
/// to `target_os` (i.e. `enabled` is true and the two hosts run different OSes).
#[inline]
pub const fn should_swap_cmd_ctrl(source_os: Os, target_os: Os, enabled: bool) -> bool {
    enabled
        && !matches!(
            (source_os, target_os),
            (Os::Windows, Os::Windows) | (Os::MacOs, Os::MacOs)
        )
}

/// Apply optional cross-OS Ctrl/Cmd swapping to a HID usage (legacy helper).
#[inline]
pub const fn remap_for_target(usage: u16, source_os: Os, target_os: Os, swap_enabled: bool) -> u16 {
    if should_swap_cmd_ctrl(source_os, target_os, swap_enabled) {
        swap_cmd_ctrl(usage)
    } else {
        usage
    }
}

/// Apply the Space's [`ModifierLayout`] remapping for a key captured on `source_os` and sent to
/// `target_os`.
///
/// Must be applied **exactly once**, by the host that captured the physical key.
/// When `source_os == target_os`, this is always identity.
#[inline]
pub const fn remap_modifier(
    usage: u16,
    source_os: Os,
    target_os: Os,
    layout: ModifierLayout,
) -> u16 {
    if matches!(
        (source_os, target_os),
        (Os::Windows, Os::Windows) | (Os::MacOs, Os::MacOs)
    ) {
        return usage;
    }
    match layout {
        ModifierLayout::Positional => swap_alt_gui(usage),
        ModifierLayout::CtrlCmdSwap => swap_cmd_ctrl(usage),
        ModifierLayout::None => usage,
    }
}

/// Returns `true` if `usage` is a standard USB HID modifier key (`0xE0..=0xE7`).
#[inline]
pub const fn is_modifier(usage: u16) -> bool {
    matches!(usage, hid::KEY_LEFT_CONTROL..=hid::KEY_RIGHT_GUI)
}

/// Linux input event codes (`KEY_*` in `linux/input-event-codes.h`) against USB HID usages.
///
/// The same numbers serve three places: the kernel's event devices and `uinput`, libei, and the X
/// server, whose keycode is the event code plus [`X11_KEYCODE_OFFSET`] under the `evdev` rules that
/// every current X server and XWayland use. Like the other two tables this is a bijection; the one
/// HID usage that shares a code (`KEY_NON_US_HASH`) is handled in [`hid_to_evdev`].
pub const EVDEV_HID_TABLE: &[(u16, u16)] = &[
    (1, hid::KEY_ESCAPE),
    (2, hid::KEY_1),
    (3, hid::KEY_2),
    (4, hid::KEY_3),
    (5, hid::KEY_4),
    (6, hid::KEY_5),
    (7, hid::KEY_6),
    (8, hid::KEY_7),
    (9, hid::KEY_8),
    (10, hid::KEY_9),
    (11, hid::KEY_0),
    (12, hid::KEY_MINUS),
    (13, hid::KEY_EQUAL),
    (14, hid::KEY_BACKSPACE),
    (15, hid::KEY_TAB),
    (16, hid::KEY_Q),
    (17, hid::KEY_W),
    (18, hid::KEY_E),
    (19, hid::KEY_R),
    (20, hid::KEY_T),
    (21, hid::KEY_Y),
    (22, hid::KEY_U),
    (23, hid::KEY_I),
    (24, hid::KEY_O),
    (25, hid::KEY_P),
    (26, hid::KEY_LEFT_BRACKET),
    (27, hid::KEY_RIGHT_BRACKET),
    (28, hid::KEY_ENTER),
    (29, hid::KEY_LEFT_CONTROL),
    (30, hid::KEY_A),
    (31, hid::KEY_S),
    (32, hid::KEY_D),
    (33, hid::KEY_F),
    (34, hid::KEY_G),
    (35, hid::KEY_H),
    (36, hid::KEY_J),
    (37, hid::KEY_K),
    (38, hid::KEY_L),
    (39, hid::KEY_SEMICOLON),
    (40, hid::KEY_QUOTE),
    (41, hid::KEY_GRAVE),
    (42, hid::KEY_LEFT_SHIFT),
    (43, hid::KEY_BACKSLASH),
    (44, hid::KEY_Z),
    (45, hid::KEY_X),
    (46, hid::KEY_C),
    (47, hid::KEY_V),
    (48, hid::KEY_B),
    (49, hid::KEY_N),
    (50, hid::KEY_M),
    (51, hid::KEY_COMMA),
    (52, hid::KEY_PERIOD),
    (53, hid::KEY_SLASH),
    (54, hid::KEY_RIGHT_SHIFT),
    (55, hid::KEY_KP_MULTIPLY),
    (56, hid::KEY_LEFT_ALT),
    (57, hid::KEY_SPACE),
    (58, hid::KEY_CAPS_LOCK),
    (59, hid::KEY_F1),
    (60, hid::KEY_F2),
    (61, hid::KEY_F3),
    (62, hid::KEY_F4),
    (63, hid::KEY_F5),
    (64, hid::KEY_F6),
    (65, hid::KEY_F7),
    (66, hid::KEY_F8),
    (67, hid::KEY_F9),
    (68, hid::KEY_F10),
    (69, hid::KEY_NUM_LOCK),
    (70, hid::KEY_SCROLL_LOCK),
    (71, hid::KEY_KP_7),
    (72, hid::KEY_KP_8),
    (73, hid::KEY_KP_9),
    (74, hid::KEY_KP_MINUS),
    (75, hid::KEY_KP_4),
    (76, hid::KEY_KP_5),
    (77, hid::KEY_KP_6),
    (78, hid::KEY_KP_PLUS),
    (79, hid::KEY_KP_1),
    (80, hid::KEY_KP_2),
    (81, hid::KEY_KP_3),
    (82, hid::KEY_KP_0),
    (83, hid::KEY_KP_DECIMAL),
    (86, hid::KEY_NON_US_BACKSLASH), // KEY_102ND
    (87, hid::KEY_F11),
    (88, hid::KEY_F12),
    (89, hid::KEY_INTERNATIONAL1),  // KEY_RO
    (92, hid::KEY_INTERNATIONAL4),  // KEY_HENKAN
    (93, hid::KEY_INTERNATIONAL2),  // KEY_KATAKANAHIRAGANA
    (94, hid::KEY_INTERNATIONAL5),  // KEY_MUHENKAN
    (96, hid::KEY_KP_ENTER),
    (97, hid::KEY_RIGHT_CONTROL),
    (98, hid::KEY_KP_DIVIDE),
    (99, hid::KEY_PRINT_SCREEN),    // KEY_SYSRQ
    (100, hid::KEY_RIGHT_ALT),
    (102, hid::KEY_HOME),
    (103, hid::KEY_UP_ARROW),
    (104, hid::KEY_PAGE_UP),
    (105, hid::KEY_LEFT_ARROW),
    (106, hid::KEY_RIGHT_ARROW),
    (107, hid::KEY_END),
    (108, hid::KEY_DOWN_ARROW),
    (109, hid::KEY_PAGE_DOWN),
    (110, hid::KEY_INSERT),
    (111, hid::KEY_DELETE),
    (113, hid::KEY_MUTE),
    (114, hid::KEY_VOLUME_DOWN),
    (115, hid::KEY_VOLUME_UP),
    (117, hid::KEY_KP_EQUAL),
    (119, hid::KEY_PAUSE),
    (121, hid::KEY_KP_COMMA),
    (122, hid::KEY_LANG1),          // KEY_HANGEUL
    (123, hid::KEY_LANG2),          // KEY_HANJA
    (124, hid::KEY_INTERNATIONAL3), // KEY_YEN
    (125, hid::KEY_LEFT_GUI),       // KEY_LEFTMETA
    (126, hid::KEY_RIGHT_GUI),      // KEY_RIGHTMETA
    (127, hid::KEY_APPLICATION),    // KEY_COMPOSE
    (183, hid::KEY_F13),
    (184, hid::KEY_F14),
    (185, hid::KEY_F15),
    (186, hid::KEY_F16),
    (187, hid::KEY_F17),
    (188, hid::KEY_F18),
    (189, hid::KEY_F19),
    (190, hid::KEY_F20),
    (191, hid::KEY_F21),
    (192, hid::KEY_F22),
    (193, hid::KEY_F23),
    (194, hid::KEY_F24),
];

/// An X11 keycode is the Linux event code plus this, under the `evdev` keycode rules.
pub const X11_KEYCODE_OFFSET: u16 = 8;

/// Convert a Linux input event code (`KEY_*`) to a USB HID Usage Page `0x07` code.
pub fn evdev_to_hid(code: u16) -> Option<u16> {
    EVDEV_HID_TABLE
        .iter()
        .find_map(|&(c, usage)| (c == code).then_some(usage))
}

/// Convert a USB HID Usage Page `0x07` code to a Linux input event code (`KEY_*`).
pub fn hid_to_evdev(usage: u16) -> Option<u16> {
    // The kernel gives ISO Non-US Hash the same code as Backslash, as Windows does.
    if usage == hid::KEY_NON_US_HASH {
        return Some(43);
    }
    EVDEV_HID_TABLE
        .iter()
        .find_map(|&(c, h)| (h == usage).then_some(c))
}

/// Convert an X11 keycode to a USB HID usage (see [`X11_KEYCODE_OFFSET`]).
pub fn x11_keycode_to_hid(keycode: u8) -> Option<u16> {
    evdev_to_hid(u16::from(keycode).checked_sub(X11_KEYCODE_OFFSET)?)
}

/// Convert a USB HID usage to an X11 keycode (see [`X11_KEYCODE_OFFSET`]).
pub fn hid_to_x11_keycode(usage: u16) -> Option<u8> {
    u8::try_from(hid_to_evdev(usage)? + X11_KEYCODE_OFFSET).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn linux_table_is_strict_bijection() {
        let mut codes = HashSet::new();
        let mut usages = HashSet::new();
        for &(code, usage) in EVDEV_HID_TABLE {
            assert!(codes.insert(code), "duplicate Linux event code in EVDEV_HID_TABLE: {code}");
            assert!(usages.insert(usage), "duplicate HID usage in EVDEV_HID_TABLE: 0x{usage:02X}");
            assert_eq!(evdev_to_hid(code), Some(usage));
            assert_eq!(hid_to_evdev(usage), Some(code));
            let keycode = hid_to_x11_keycode(usage).expect("every table entry fits an X11 keycode");
            assert_eq!(u16::from(keycode), code + X11_KEYCODE_OFFSET);
            assert_eq!(x11_keycode_to_hid(keycode), Some(usage));
        }
    }

    /// Spot checks against `linux/input-event-codes.h`, so a slip in the table cannot hide behind
    /// the round trip.
    #[test]
    fn linux_codes_match_the_kernel_header() {
        let cases = [
            (hid::KEY_A, 30),
            (hid::KEY_Z, 44),
            (hid::KEY_1, 2),
            (hid::KEY_0, 11),
            (hid::KEY_ENTER, 28),
            (hid::KEY_ESCAPE, 1),
            (hid::KEY_SPACE, 57),
            (hid::KEY_F1, 59),
            (hid::KEY_F12, 88),
            (hid::KEY_LEFT_CONTROL, 29),
            (hid::KEY_LEFT_SHIFT, 42),
            (hid::KEY_LEFT_ALT, 56),
            (hid::KEY_LEFT_GUI, 125),
            (hid::KEY_RIGHT_CONTROL, 97),
            (hid::KEY_RIGHT_SHIFT, 54),
            (hid::KEY_RIGHT_ALT, 100),
            (hid::KEY_RIGHT_GUI, 126),
            (hid::KEY_UP_ARROW, 103),
            (hid::KEY_DOWN_ARROW, 108),
            (hid::KEY_LEFT_ARROW, 105),
            (hid::KEY_RIGHT_ARROW, 106),
            (hid::KEY_DELETE, 111),
            (hid::KEY_PRINT_SCREEN, 99),
            (hid::KEY_KP_ENTER, 96),
            (hid::KEY_NON_US_BACKSLASH, 86),
            (hid::KEY_VOLUME_UP, 115),
            (hid::KEY_VOLUME_DOWN, 114),
            (hid::KEY_F13, 183),
        ];
        for (usage, code) in cases {
            assert_eq!(hid_to_evdev(usage), Some(code), "usage 0x{usage:02X}");
        }
        // The X server's well-known numbers: Escape 9, A 38, Return 36.
        assert_eq!(hid_to_x11_keycode(hid::KEY_ESCAPE), Some(9));
        assert_eq!(hid_to_x11_keycode(hid::KEY_A), Some(38));
        assert_eq!(hid_to_x11_keycode(hid::KEY_ENTER), Some(36));
        assert_eq!(x11_keycode_to_hid(7), None);
    }

    #[test]
    fn linux_non_us_hash_shares_the_backslash_code() {
        assert_eq!(hid_to_evdev(hid::KEY_NON_US_HASH), hid_to_evdev(hid::KEY_BACKSLASH));
        assert_eq!(evdev_to_hid(43), Some(hid::KEY_BACKSLASH));
    }

    /// Every key Windows and macOS can both send must exist on Linux, or a key would work between
    /// the two older systems and be lost on the way to the third.
    #[test]
    fn linux_covers_every_key_the_other_two_tables_share() {
        for &(_, usage) in WIN_HID_TABLE {
            if hid_to_mac_keycode(usage).is_some() {
                assert!(hid_to_evdev(usage).is_some(), "usage 0x{usage:02X} has no Linux code");
            }
        }
    }

    #[test]
    fn windows_table_is_strict_bijection() {
        let mut scancodes = HashSet::new();
        let mut usages = HashSet::new();

        for &(sc, usage) in WIN_HID_TABLE {
            assert!(
                scancodes.insert(sc),
                "duplicate Windows scancode in WIN_HID_TABLE: {sc:?}"
            );
            assert!(
                usages.insert(usage),
                "duplicate HID usage in WIN_HID_TABLE: 0x{usage:02X}"
            );
            assert_eq!(
                win_scancode_to_hid(sc),
                Some(usage),
                "win->hid failed for {sc:?}"
            );
            assert_eq!(
                hid_to_win_scancode(usage),
                Some(sc),
                "hid->win failed for 0x{usage:02X}"
            );
        }
    }

    #[test]
    fn macos_table_is_strict_bijection() {
        let mut keycodes = HashSet::new();
        let mut usages = HashSet::new();

        for &(vk, usage) in MAC_HID_TABLE {
            assert!(
                keycodes.insert(vk),
                "duplicate macOS keycode in MAC_HID_TABLE: 0x{vk:02X}"
            );
            assert!(
                usages.insert(usage),
                "duplicate HID usage in MAC_HID_TABLE: 0x{usage:02X}"
            );
            assert_eq!(
                mac_keycode_to_hid(vk),
                Some(usage),
                "mac->hid failed for 0x{vk:02X}"
            );
            assert_eq!(
                hid_to_mac_keycode(usage),
                Some(vk),
                "hid->mac failed for 0x{usage:02X}"
            );
        }
    }

    #[test]
    fn windows_extended_and_special_keys() {
        let cases = [
            (WinScancode::extended(0x48), hid::KEY_UP_ARROW),
            (WinScancode::extended(0x50), hid::KEY_DOWN_ARROW),
            (WinScancode::extended(0x4B), hid::KEY_LEFT_ARROW),
            (WinScancode::extended(0x4D), hid::KEY_RIGHT_ARROW),
            (WinScancode::extended(0x52), hid::KEY_INSERT),
            (WinScancode::extended(0x53), hid::KEY_DELETE),
            (WinScancode::extended(0x47), hid::KEY_HOME),
            (WinScancode::extended(0x4F), hid::KEY_END),
            (WinScancode::extended(0x49), hid::KEY_PAGE_UP),
            (WinScancode::extended(0x51), hid::KEY_PAGE_DOWN),
            (WinScancode::extended(0x1D), hid::KEY_RIGHT_CONTROL),
            (WinScancode::extended(0x38), hid::KEY_RIGHT_ALT),
            (WinScancode::extended(0x5B), hid::KEY_LEFT_GUI),
            (WinScancode::extended(0x5C), hid::KEY_RIGHT_GUI),
            (WinScancode::extended(0x1C), hid::KEY_KP_ENTER),
            (WinScancode::extended(0x35), hid::KEY_KP_DIVIDE),
            (WinScancode::extended(0x5D), hid::KEY_APPLICATION),
            (WinScancode::extended(0x37), hid::KEY_PRINT_SCREEN),
            (WinScancode::extended(0x45), hid::KEY_NUM_LOCK),
            (WinScancode::standard(0x45), hid::KEY_PAUSE),
        ];
        for (sc, usage) in cases {
            assert_eq!(win_scancode_to_hid(sc), Some(usage));
            assert_eq!(hid_to_win_scancode(usage), Some(sc));
        }

        // Non-canonical decode aliases.
        assert_eq!(
            win_scancode_to_hid(WinScancode::standard(0x54)),
            Some(hid::KEY_PRINT_SCREEN)
        );
        assert_eq!(
            win_scancode_to_hid(WinScancode::extended(0x36)),
            Some(hid::KEY_RIGHT_SHIFT)
        );
        assert_eq!(
            win_scancode_to_hid(WinScancode::extended(0x46)),
            Some(hid::KEY_PAUSE)
        );
        assert_eq!(
            win_scancode_to_hid(WinScancode::from_packed(0xE11D)),
            Some(hid::KEY_PAUSE)
        );
        assert_eq!(
            WinScancode::from_packed(0xE048),
            WinScancode::extended(0x48)
        );
        assert_eq!(WinScancode::extended(0x48).to_packed(), 0xE048);
    }

    #[test]
    fn macos_special_iso_jis_and_f1_to_f20() {
        // ISO section key.
        assert_eq!(mac_keycode_to_hid(0x0A), Some(hid::KEY_NON_US_BACKSLASH));
        assert_eq!(hid_to_mac_keycode(hid::KEY_NON_US_BACKSLASH), Some(0x0A));

        // JIS keys.
        assert_eq!(mac_keycode_to_hid(0x5D), Some(hid::KEY_INTERNATIONAL3));
        assert_eq!(mac_keycode_to_hid(0x5E), Some(hid::KEY_INTERNATIONAL1));
        assert_eq!(mac_keycode_to_hid(0x5F), Some(hid::KEY_KP_COMMA));
        assert_eq!(mac_keycode_to_hid(0x66), Some(hid::KEY_LANG2));
        assert_eq!(mac_keycode_to_hid(0x68), Some(hid::KEY_LANG1));

        // All F1..F20 map round-trip.
        for usage in (hid::KEY_F1..=hid::KEY_F12).chain(hid::KEY_F13..=hid::KEY_F20) {
            let vk = hid_to_mac_keycode(usage)
                .unwrap_or_else(|| panic!("missing mac keycode for HID 0x{usage:02X}"));
            assert_eq!(mac_keycode_to_hid(vk), Some(usage));
        }

        // Cross-OS round-trip for every core key (A-Z, 0-9, F1-F20, arrows, modifiers, numpad).
        let core_usages = (hid::KEY_A..=hid::KEY_Z)
            .chain(hid::KEY_1..=hid::KEY_0)
            .chain(hid::KEY_F1..=hid::KEY_F12)
            .chain(hid::KEY_F13..=hid::KEY_F20)
            .chain(hid::KEY_INSERT..=hid::KEY_KP_DECIMAL)
            .chain(hid::KEY_LEFT_CONTROL..=hid::KEY_RIGHT_GUI);

        for usage in core_usages {
            let win = hid_to_win_scancode(usage).expect("win scancode");
            let hid_from_win = win_scancode_to_hid(win).expect("win->hid");
            let mac = hid_to_mac_keycode(hid_from_win).expect("mac keycode");
            let hid_from_mac = mac_keycode_to_hid(mac).expect("mac->hid");
            assert_eq!(
                hid_from_mac, usage,
                "Win<->Mac round-trip failed for 0x{usage:02X}"
            );
        }
    }

    #[test]
    fn swap_cmd_ctrl_is_involution_and_os_aware() {
        assert_eq!(swap_cmd_ctrl(hid::KEY_LEFT_CONTROL), hid::KEY_LEFT_GUI);
        assert_eq!(swap_cmd_ctrl(hid::KEY_LEFT_GUI), hid::KEY_LEFT_CONTROL);
        assert_eq!(swap_cmd_ctrl(hid::KEY_RIGHT_CONTROL), hid::KEY_RIGHT_GUI);
        assert_eq!(swap_cmd_ctrl(hid::KEY_RIGHT_GUI), hid::KEY_RIGHT_CONTROL);
        assert_eq!(swap_cmd_ctrl(hid::KEY_A), hid::KEY_A);

        for u in 0u16..=0xFF {
            assert_eq!(swap_cmd_ctrl(swap_cmd_ctrl(u)), u);
        }

        assert_eq!(
            remap_for_target(hid::KEY_LEFT_CONTROL, Os::Windows, Os::MacOs, true),
            hid::KEY_LEFT_GUI
        );
        assert_eq!(
            remap_for_target(hid::KEY_LEFT_CONTROL, Os::Windows, Os::Windows, true),
            hid::KEY_LEFT_CONTROL
        );
        assert_eq!(
            remap_for_target(hid::KEY_LEFT_CONTROL, Os::Windows, Os::MacOs, false),
            hid::KEY_LEFT_CONTROL
        );
        assert!(is_modifier(hid::KEY_LEFT_CONTROL));
        assert!(is_modifier(hid::KEY_RIGHT_GUI));
        assert!(!is_modifier(hid::KEY_A));
    }

    #[test]
    fn modifier_layout_positional_ctrl_cmd_swap_and_none_both_directions() {
        // macOS Fn (kVK_Function = 0x3F) is never mapped / never forwarded.
        assert_eq!(mac_keycode_to_hid(0x3F), None);

        // Positional: Windows -> macOS
        // Bottom-left: LCtrl -> LControl, LGUI(Win) -> LOption(LAlt), LAlt -> LCommand(LGUI).
        // Bottom-right: RAlt -> RCommand(RGUI), RGUI -> ROption(RAlt), RCtrl -> RControl.
        let win_to_mac = [
            (hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_CONTROL),
            (hid::KEY_LEFT_GUI, hid::KEY_LEFT_ALT),
            (hid::KEY_LEFT_ALT, hid::KEY_LEFT_GUI),
            (hid::KEY_RIGHT_ALT, hid::KEY_RIGHT_GUI),
            (hid::KEY_RIGHT_GUI, hid::KEY_RIGHT_ALT),
            (hid::KEY_RIGHT_CONTROL, hid::KEY_RIGHT_CONTROL),
            (hid::KEY_LEFT_SHIFT, hid::KEY_LEFT_SHIFT),
            (hid::KEY_RIGHT_SHIFT, hid::KEY_RIGHT_SHIFT),
            (hid::KEY_A, hid::KEY_A),
        ];
        for (src, expected) in win_to_mac {
            assert_eq!(
                remap_modifier(src, Os::Windows, Os::MacOs, ModifierLayout::Positional),
                expected,
                "Win->Mac Positional mismatch for 0x{src:02X}"
            );
            // Exact inverse: macOS -> Windows maps `expected` back to `src`.
            assert_eq!(
                remap_modifier(expected, Os::MacOs, Os::Windows, ModifierLayout::Positional),
                src,
                "Mac->Win Positional inverse mismatch for 0x{expected:02X}"
            );
            // Same OS is always identity.
            assert_eq!(
                remap_modifier(src, Os::Windows, Os::Windows, ModifierLayout::Positional),
                src
            );
            assert_eq!(
                remap_modifier(src, Os::MacOs, Os::MacOs, ModifierLayout::Positional),
                src
            );
        }

        // CtrlCmdSwap: v0.1 behaviour across OS boundaries.
        let ctrl_cmd_cases = [
            (hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_GUI),
            (hid::KEY_LEFT_GUI, hid::KEY_LEFT_CONTROL),
            (hid::KEY_LEFT_ALT, hid::KEY_LEFT_ALT),
            (hid::KEY_RIGHT_CONTROL, hid::KEY_RIGHT_GUI),
            (hid::KEY_RIGHT_GUI, hid::KEY_RIGHT_CONTROL),
            (hid::KEY_RIGHT_ALT, hid::KEY_RIGHT_ALT),
        ];
        for (src, expected) in ctrl_cmd_cases {
            assert_eq!(
                remap_modifier(src, Os::Windows, Os::MacOs, ModifierLayout::CtrlCmdSwap),
                expected
            );
            assert_eq!(
                remap_modifier(expected, Os::MacOs, Os::Windows, ModifierLayout::CtrlCmdSwap),
                src
            );
            assert_eq!(
                remap_modifier(src, Os::Windows, Os::Windows, ModifierLayout::CtrlCmdSwap),
                src
            );
        }

        // None: always identity in both directions.
        for u in 0u16..=0xFF {
            assert_eq!(
                remap_modifier(u, Os::Windows, Os::MacOs, ModifierLayout::None),
                u
            );
            assert_eq!(
                remap_modifier(u, Os::MacOs, Os::Windows, ModifierLayout::None),
                u
            );
            // Involution holds for every layout across opposing OSes.
            for layout in [
                ModifierLayout::Positional,
                ModifierLayout::CtrlCmdSwap,
                ModifierLayout::None,
            ] {
                let mapped = remap_modifier(u, Os::Windows, Os::MacOs, layout);
                let roundtrip = remap_modifier(mapped, Os::MacOs, Os::Windows, layout);
                assert_eq!(roundtrip, u);
            }
        }
    }
}
