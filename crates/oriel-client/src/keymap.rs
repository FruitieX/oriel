//! winit physical keys → USB HID usages.

use winit::keyboard::KeyCode;

/// The USB HID usage of a key as winit reports it, with macOS's ISO
/// keyboard quirk undone. There the key right of left Shift reports the
/// grave key's code (0x32) and the one left of 1 the ISO section code
/// (0x0A); winit makes both `Backquote`, so the raw code is read from the
/// event AppKit is dispatching. Before this the first sent a backtick.
pub fn physical_usage(key: winit::keyboard::PhysicalKey) -> Option<u16> {
    use winit::keyboard::PhysicalKey;
    #[cfg(target_os = "macos")]
    if key == PhysicalKey::Code(KeyCode::Backquote) {
        use oriel_proto::keys::{BACKQUOTE, NON_US_BACKSLASH};
        return Some(match (mac::current_key_code(), mac::iso_keyboard()) {
            (Some(0x32), true) | (Some(0x0a), false) => NON_US_BACKSLASH,
            _ => BACKQUOTE,
        });
    }
    // macOS turns a PC keyboard's Print Screen, Scroll Lock and Pause into
    // F13, F14 and F15 (the keys in their place on Apple's extended
    // keyboards), so a Windows or Linux host would get F13 for Print
    // Screen. Send them as the PC keys, as Boot Camp does.
    #[cfg(target_os = "macos")]
    {
        use oriel_proto::keys::{PAUSE, PRINT_SCREEN, SCROLL_LOCK};
        match key {
            PhysicalKey::Code(KeyCode::F13) => return Some(PRINT_SCREEN),
            PhysicalKey::Code(KeyCode::F14) => return Some(SCROLL_LOCK),
            PhysicalKey::Code(KeyCode::F15) => return Some(PAUSE),
            _ => {}
        }
    }
    match key {
        PhysicalKey::Code(code) => hid_usage(code),
        PhysicalKey::Unidentified(_) => None,
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2::{class, msg_send, runtime::AnyObject};

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn LMGetKbdType() -> u8;
        fn KBGetLayoutType(keyboard_type: i16) -> u32;
    }

    /// The keyboard typed on last is ISO (it can change with an external
    /// keyboard, so this is asked on every key).
    pub fn iso_keyboard() -> bool {
        const ISO: u32 = u32::from_be_bytes(*b"ISO ");
        // SAFETY: plain queries of the current keyboard type.
        unsafe { KBGetLayoutType(LMGetKbdType() as i16) == ISO }
    }

    /// The virtual key code of the key event AppKit is dispatching (winit
    /// handles key events while it does). Main thread only.
    pub fn current_key_code() -> Option<u16> {
        const KEY_DOWN: usize = 10;
        const KEY_UP: usize = 11;
        // SAFETY: NSApplication and NSEvent messages on the main thread;
        // keyCode is only asked of key events (others raise).
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let event: *mut AnyObject = msg_send![app, currentEvent];
            if event.is_null() {
                return None;
            }
            let kind: usize = msg_send![event, type];
            if kind != KEY_DOWN && kind != KEY_UP {
                return None;
            }
            let code: u16 = msg_send![event, keyCode];
            Some(code)
        }
    }
}

pub fn hid_usage(key: KeyCode) -> Option<u16> {
    use KeyCode::*;
    Some(match key {
        KeyA => 0x04,
        KeyB => 0x05,
        KeyC => 0x06,
        KeyD => 0x07,
        KeyE => 0x08,
        KeyF => 0x09,
        KeyG => 0x0A,
        KeyH => 0x0B,
        KeyI => 0x0C,
        KeyJ => 0x0D,
        KeyK => 0x0E,
        KeyL => 0x0F,
        KeyM => 0x10,
        KeyN => 0x11,
        KeyO => 0x12,
        KeyP => 0x13,
        KeyQ => 0x14,
        KeyR => 0x15,
        KeyS => 0x16,
        KeyT => 0x17,
        KeyU => 0x18,
        KeyV => 0x19,
        KeyW => 0x1A,
        KeyX => 0x1B,
        KeyY => 0x1C,
        KeyZ => 0x1D,
        Digit1 => 0x1E,
        Digit2 => 0x1F,
        Digit3 => 0x20,
        Digit4 => 0x21,
        Digit5 => 0x22,
        Digit6 => 0x23,
        Digit7 => 0x24,
        Digit8 => 0x25,
        Digit9 => 0x26,
        Digit0 => 0x27,
        Enter => 0x28,
        Escape => 0x29,
        Backspace => 0x2A,
        Tab => 0x2B,
        Space => 0x2C,
        Minus => 0x2D,
        Equal => 0x2E,
        BracketLeft => 0x2F,
        BracketRight => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backquote => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        CapsLock => 0x39,
        F1 => 0x3A,
        F2 => 0x3B,
        F3 => 0x3C,
        F4 => 0x3D,
        F5 => 0x3E,
        F6 => 0x3F,
        F7 => 0x40,
        F8 => 0x41,
        F9 => 0x42,
        F10 => 0x43,
        F11 => 0x44,
        F12 => 0x45,
        PrintScreen => 0x46,
        ScrollLock => 0x47,
        Pause => 0x48,
        Insert => 0x49,
        Home => 0x4A,
        PageUp => 0x4B,
        Delete => 0x4C,
        End => 0x4D,
        PageDown => 0x4E,
        ArrowRight => 0x4F,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        NumLock => 0x53,
        NumpadDivide => 0x54,
        NumpadMultiply => 0x55,
        NumpadSubtract => 0x56,
        NumpadAdd => 0x57,
        NumpadEnter => 0x58,
        Numpad1 => 0x59,
        Numpad2 => 0x5A,
        Numpad3 => 0x5B,
        Numpad4 => 0x5C,
        Numpad5 => 0x5D,
        Numpad6 => 0x5E,
        Numpad7 => 0x5F,
        Numpad8 => 0x60,
        Numpad9 => 0x61,
        Numpad0 => 0x62,
        NumpadDecimal => 0x63,
        IntlBackslash => 0x64,
        ContextMenu => 0x65,
        NumpadEqual => 0x67,
        F13 => 0x68,
        F14 => 0x69,
        F15 => 0x6A,
        F16 => 0x6B,
        F17 => 0x6C,
        F18 => 0x6D,
        F19 => 0x6E,
        F20 => 0x6F,
        F21 => 0x70,
        F22 => 0x71,
        F23 => 0x72,
        F24 => 0x73,
        IntlRo => 0x87,
        KanaMode => 0x88,
        IntlYen => 0x89,
        Convert => 0x8A,
        NonConvert => 0x8B,
        ControlLeft => 0xE0,
        ShiftLeft => 0xE1,
        AltLeft => 0xE2,
        SuperLeft => 0xE3,
        ControlRight => 0xE4,
        ShiftRight => 0xE5,
        AltRight => 0xE6,
        SuperRight => 0xE7,
        _ => return None,
    })
}

/// The USB HID usage of a Linux (evdev) key code, which is what Android
/// calls a scan code.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn evdev_usage(code: i32) -> Option<u16> {
    // From KEY_ESC (1); 0: not a key hosts know.
    #[rustfmt::skip]
    const FIRST: [u8; 127] = [
        0x29, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, // Esc 1-9
        0x27, 0x2D, 0x2E, 0x2A, 0x2B, 0x14, 0x1A, 0x08, 0x15, 0x17, // 0 - = Bksp Tab QWERT
        0x1C, 0x18, 0x0C, 0x12, 0x13, 0x2F, 0x30, 0x28, 0xE0, 0x04, // YUIOP [ ] Enter Ctrl A
        0x16, 0x07, 0x09, 0x0A, 0x0B, 0x0D, 0x0E, 0x0F, 0x33, 0x34, // SDFGHJKL ; '
        0x35, 0xE1, 0x31, 0x1D, 0x1B, 0x06, 0x19, 0x05, 0x11, 0x10, // ` Shift \ ZXCVBNM
        0x36, 0x37, 0x38, 0xE5, 0x55, 0xE2, 0x2C, 0x39, 0x3A, 0x3B, // , . / RShift KP* Alt Space Caps F1 F2
        0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x53, 0x47, // F3-F10 NumLock ScrollLock
        0x5F, 0x60, 0x61, 0x56, 0x5C, 0x5D, 0x5E, 0x57, 0x59, 0x5A, // KP 789- 456+ 12
        0x5B, 0x62, 0x63, 0x00, 0x00, 0x64, 0x44, 0x45, 0x87, 0x00, // KP 30. - - 102nd F11 F12 Ro -
        0x00, 0x8A, 0x88, 0x8B, 0x00, 0x58, 0xE4, 0x54, 0x46, 0xE6, // Henkan Kana Muhenkan KPEnter RCtrl KP/ SysRq RAlt
        0x00, 0x4A, 0x52, 0x4B, 0x50, 0x4F, 0x4D, 0x51, 0x4E, 0x49, // Home Up PgUp Left Right End Down PgDn Ins
        0x4C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x67, 0x00, 0x48, 0x00, // Del ... KP= Pause
        0x00, 0x00, 0x00, 0x89, 0xE3, 0xE7, 0x65,                   // Yen Meta RMeta Compose
    ];
    match code {
        1..=127 => Some(FIRST[code as usize - 1].into()).filter(|u| *u != 0),
        183..=194 => Some(0x68 + (code - 183) as u16), // F13..F24
        _ => None,
    }
}

/// egui's name for the key with this HID usage.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn egui_key(usage: u16) -> Option<egui::Key> {
    let name = match usage {
        0x04..=0x1D => char::from(b'A' + (usage - 0x04) as u8).to_string(),
        0x1E..=0x26 => char::from(b'1' + (usage - 0x1E) as u8).to_string(),
        0x59..=0x61 => char::from(b'1' + (usage - 0x59) as u8).to_string(),
        0x27 | 0x62 => "0".into(),
        0x3A..=0x45 => format!("F{}", usage - 0x3A + 1),
        0x68..=0x73 => format!("F{}", usage - 0x68 + 13),
        _ => match usage {
            0x28 | 0x58 => "Enter",
            0x29 => "Escape",
            0x2A => "Backspace",
            0x2B => "Tab",
            0x2C => "Space",
            0x2D | 0x56 => "Minus",
            0x2E => "Equals",
            0x2F => "OpenBracket",
            0x30 => "CloseBracket",
            0x31 => "Backslash",
            0x33 => "Semicolon",
            0x34 => "Quote",
            0x35 => "Backtick",
            0x36 => "Comma",
            0x37 => "Period",
            0x38 => "Slash",
            0x49 => "Insert",
            0x4A => "Home",
            0x4B => "PageUp",
            0x4C => "Delete",
            0x4D => "End",
            0x4E => "PageDown",
            0x4F => "ArrowRight",
            0x50 => "ArrowLeft",
            0x51 => "ArrowDown",
            0x52 => "ArrowUp",
            _ => return None,
        }
        .into(),
    };
    egui::Key::from_name(&name)
}

/// A key on the row touch screens show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKey {
    /// A modifier that latches for the next key (index into `app::STICKY`).
    Latch(usize),
    /// Keys to press together, the modifiers first.
    Chord(Vec<u16>),
}

/// What the key row has unless changed.
pub const DEFAULT_KEY_ROW: &str = "Esc Tab Ctrl Alt Shift Win Left Up Down Right";

/// More for it, offered in the settings.
pub const KEY_ROW_CHOICES: [&str; 43] = [
    "Esc",
    "Tab",
    "Ctrl",
    "Alt",
    "Shift",
    "Win",
    "Left",
    "Up",
    "Down",
    "Right",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Insert",
    "Delete",
    "Enter",
    "PrintScreen",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "Ctrl+C",
    "Ctrl+V",
    "Ctrl+X",
    "Ctrl+Z",
    "Ctrl+A",
    "Ctrl+S",
    "Ctrl+W",
    "Ctrl+T",
    "Alt+Tab",
    "Alt+F4",
    "Win+D",
    "Win+Tab",
    "Ctrl+Shift+Esc",
];

/// One entry of the key row, such as "F5", "Ctrl" or "Ctrl+Shift+T".
pub fn row_key(text: &str) -> Option<RowKey> {
    use oriel_proto::keys::*;
    let latch = match text.to_ascii_lowercase().as_str() {
        "ctrl" => Some(0),
        "alt" => Some(1),
        "shift" => Some(2),
        "win" | "super" | "cmd" => Some(3),
        _ => None,
    };
    if let Some(i) = latch {
        return Some(RowKey::Latch(i));
    }
    let s = Shortcut::parse(text)?;
    let mut keys: Vec<u16> = [
        (s.ctrl, CONTROL_LEFT),
        (s.alt, ALT_LEFT),
        (s.shift, SHIFT_LEFT),
        (s.logo, META_LEFT),
    ]
    .into_iter()
    .filter_map(|(on, usage)| on.then_some(usage))
    .collect();
    keys.push(hid_usage(s.key)?);
    Some(RowKey::Chord(keys))
}

/// The entries of a key row (separated by spaces), without those that are
/// not keys.
pub fn key_row(text: &str) -> Vec<(String, RowKey)> {
    text.split_whitespace()
        .filter_map(|t| Some((t.to_string(), row_key(t)?)))
        .collect()
}

/// Viewer commands that can be bound to a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Command {
    /// Open the menu and release keyboard and mouse.
    Menu,
    Fullscreen,
    NextDisplay,
    PreviousDisplay,
    Stats,
    /// Open the start window, to connect to another computer too.
    Computers,
    Disconnect,
}

impl Command {
    pub const ALL: [Command; 7] = [
        Command::Menu,
        Command::Fullscreen,
        Command::NextDisplay,
        Command::PreviousDisplay,
        Command::Stats,
        Command::Computers,
        Command::Disconnect,
    ];

    /// Key in the `[shortcuts]` table of client.toml.
    pub fn id(self) -> &'static str {
        match self {
            Command::Menu => "menu",
            Command::Fullscreen => "fullscreen",
            Command::NextDisplay => "next_display",
            Command::PreviousDisplay => "previous_display",
            Command::Stats => "stats",
            Command::Computers => "computers",
            Command::Disconnect => "disconnect",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Command::Menu => "Open menu",
            Command::Fullscreen => "Toggle fullscreen",
            Command::NextDisplay => "Next display",
            Command::PreviousDisplay => "Previous display",
            Command::Stats => "Statistics: mini, full, off",
            Command::Computers => "Other computers",
            Command::Disconnect => "Disconnect",
        }
    }

    pub fn default_shortcut(self) -> &'static str {
        match self {
            Command::Menu => "Ctrl+Alt+Shift+M",
            Command::Fullscreen => "Ctrl+Alt+Shift+F",
            Command::NextDisplay => "Ctrl+Alt+Shift+ArrowRight",
            Command::PreviousDisplay => "Ctrl+Alt+Shift+ArrowLeft",
            Command::Stats => "Ctrl+Alt+Shift+S",
            Command::Computers => "Ctrl+Alt+Shift+O",
            Command::Disconnect => "Ctrl+Alt+Shift+Q",
        }
    }
}

/// The shortcut bound to each command (unbound commands are absent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bindings(pub Vec<(Command, Shortcut)>);

impl Default for Bindings {
    fn default() -> Self {
        Self(
            Command::ALL
                .iter()
                .filter_map(|&c| Some((c, Shortcut::parse(c.default_shortcut())?)))
                .collect(),
        )
    }
}

impl Bindings {
    pub fn get(&self, command: Command) -> Option<Shortcut> {
        self.0.iter().find(|(c, _)| *c == command).map(|(_, s)| *s)
    }

    /// The menu shortcut, which is always bound.
    pub fn menu(&self) -> Shortcut {
        self.get(Command::Menu)
            .unwrap_or_else(|| Shortcut::parse(Command::Menu.default_shortcut()).unwrap())
    }

    pub fn set(&mut self, command: Command, shortcut: Option<Shortcut>) {
        self.0.retain(|(c, _)| *c != command);
        if let Some(s) = shortcut {
            self.0.push((command, s));
            self.0.sort_by_key(|(c, _)| *c);
        }
    }

    pub fn find(&self, mods: winit::keyboard::ModifiersState, key: KeyCode) -> Option<Command> {
        self.0
            .iter()
            .find(|(_, s)| s.matches(mods, key))
            .map(|(c, _)| *c)
    }

    pub fn find_hid(&self, held: &std::collections::HashSet<u16>, usage: u16) -> Option<Command> {
        self.0
            .iter()
            .find(|(_, s)| s.matches_hid(held, usage))
            .map(|(c, _)| *c)
    }
}

/// A key combination such as `Ctrl+Alt+Shift+M`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub key: KeyCode,
}

impl Shortcut {
    pub fn parse(s: &str) -> Option<Self> {
        let mut sc = Shortcut {
            ctrl: false,
            alt: false,
            shift: false,
            logo: false,
            key: KeyCode::F24,
        };
        let mut key = None;
        for part in s.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => sc.ctrl = true,
                "alt" | "option" => sc.alt = true,
                "shift" => sc.shift = true,
                "super" | "meta" | "win" | "cmd" | "logo" => sc.logo = true,
                other => key = Some(parse_key(other)?),
            }
        }
        sc.key = key?;
        Some(sc)
    }

    /// Match against HID usages: `usage` was just pressed while `held` are
    /// down.
    pub fn matches_hid(&self, held: &std::collections::HashSet<u16>, usage: u16) -> bool {
        use oriel_proto::keys::*;
        let any = |a, b| held.contains(&a) || held.contains(&b);
        hid_usage(self.key) == Some(usage)
            && any(CONTROL_LEFT, CONTROL_RIGHT) == self.ctrl
            && any(ALT_LEFT, ALT_RIGHT) == self.alt
            && any(SHIFT_LEFT, SHIFT_RIGHT) == self.shift
            && any(META_LEFT, META_RIGHT) == self.logo
    }

    pub fn matches(&self, mods: winit::keyboard::ModifiersState, key: KeyCode) -> bool {
        key == self.key
            && mods.control_key() == self.ctrl
            && mods.alt_key() == self.alt
            && mods.shift_key() == self.shift
            && mods.super_key() == self.logo
    }
}

impl std::fmt::Display for Shortcut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let logo = if cfg!(target_os = "macos") {
            "Cmd+"
        } else {
            "Super+"
        };
        let key = format!("{:?}", self.key);
        let key = key
            .strip_prefix("Key")
            .or_else(|| key.strip_prefix("Digit"))
            .unwrap_or(&key);
        let key = key.strip_prefix("Arrow").unwrap_or(key);
        write!(
            f,
            "{}{}{}{}{key}",
            if self.ctrl { "Ctrl+" } else { "" },
            if self.alt { "Alt+" } else { "" },
            if self.shift { "Shift+" } else { "" },
            if self.logo { logo } else { "" },
        )
    }
}

fn parse_key(name: &str) -> Option<KeyCode> {
    use KeyCode::*;
    let upper = name.to_ascii_uppercase();
    if upper.len() == 1 {
        let c = upper.as_bytes()[0];
        const LETTERS: [KeyCode; 26] = [
            KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN,
            KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
        ];
        const DIGITS: [KeyCode; 10] = [
            Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9,
        ];
        return match c {
            b'A'..=b'Z' => Some(LETTERS[(c - b'A') as usize]),
            b'0'..=b'9' => Some(DIGITS[(c - b'0') as usize]),
            _ => None,
        };
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()) {
        const FN: [KeyCode; 24] = [
            F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, F13, F14, F15, F16, F17, F18, F19,
            F20, F21, F22, F23, F24,
        ];
        return FN.get(n.checked_sub(1)? as usize).copied();
    }
    if let Some(n) = upper
        .strip_prefix("NUMPAD")
        .and_then(|n| n.parse::<u8>().ok())
    {
        const NUM: [KeyCode; 10] = [
            Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8,
            Numpad9,
        ];
        return NUM.get(n as usize).copied();
    }
    Some(match upper.as_str() {
        "ESC" | "ESCAPE" => Escape,
        "HOME" => Home,
        "END" => End,
        "INSERT" => Insert,
        "DELETE" => Delete,
        "PAUSE" => Pause,
        "SPACE" => Space,
        "TAB" => Tab,
        "ENTER" => Enter,
        "BACKSPACE" => Backspace,
        "SCROLLLOCK" => ScrollLock,
        "LEFT" | "ARROWLEFT" => ArrowLeft,
        "RIGHT" | "ARROWRIGHT" => ArrowRight,
        "UP" | "ARROWUP" => ArrowUp,
        "DOWN" | "ARROWDOWN" => ArrowDown,
        "PAGEUP" => PageUp,
        "PAGEDOWN" => PageDown,
        "MINUS" | "-" => Minus,
        "EQUAL" | "EQUALS" | "=" => Equal,
        "COMMA" | "," => Comma,
        "PERIOD" | "." => Period,
        "SLASH" | "/" => Slash,
        "BACKSLASH" | "\\" => Backslash,
        "SEMICOLON" | ";" => Semicolon,
        "QUOTE" | "'" => Quote,
        "BACKQUOTE" | "BACKTICK" | "`" => Backquote,
        "BRACKETLEFT" | "OPENBRACKET" | "[" => BracketLeft,
        "BRACKETRIGHT" | "CLOSEBRACKET" | "]" => BracketRight,
        "PRINTSCREEN" => PrintScreen,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_roundtrip() {
        let s = Shortcut::parse("Ctrl+Alt+Shift+M").unwrap();
        assert!(s.ctrl && s.alt && s.shift && !s.logo);
        assert_eq!(s.key, KeyCode::KeyM);
        assert_eq!(s.to_string(), "Ctrl+Alt+Shift+M");
        assert_eq!(Shortcut::parse("ctrl + f12").unwrap().key, KeyCode::F12);
        let s = Shortcut::parse("Ctrl+Alt+Shift+ArrowRight").unwrap();
        assert_eq!(s.to_string(), "Ctrl+Alt+Shift+Right");
        assert_eq!(Shortcut::parse(&s.to_string()), Some(s));
        assert_eq!(
            Shortcut::parse("Alt+PageDown").unwrap().key,
            KeyCode::PageDown
        );
        assert_eq!(Shortcut::parse("Alt+F13").unwrap().key, KeyCode::F13);
        for c in Command::ALL {
            assert!(Shortcut::parse(c.default_shortcut()).is_some(), "{c:?}");
        }
        assert!(Shortcut::parse("Ctrl+Alt").is_none());
    }

    #[test]
    fn evdev_keys() {
        for (code, key) in [
            (1, KeyCode::Escape),
            (16, KeyCode::KeyQ),
            (30, KeyCode::KeyA),
            (44, KeyCode::KeyZ),
            (53, KeyCode::Slash),
            (57, KeyCode::Space),
            (68, KeyCode::F10),
            (83, KeyCode::NumpadDecimal),
            (86, KeyCode::IntlBackslash),
            (88, KeyCode::F12),
            (97, KeyCode::ControlRight),
            (102, KeyCode::Home),
            (111, KeyCode::Delete),
            (119, KeyCode::Pause),
            (125, KeyCode::SuperLeft),
            (127, KeyCode::ContextMenu),
            (183, KeyCode::F13),
        ] {
            assert_eq!(evdev_usage(code), hid_usage(key), "{key:?}");
        }
        assert_eq!(evdev_usage(0), None);
        assert_eq!(evdev_usage(113), None); // Mute
        // No usage twice.
        let all: Vec<u16> = (1..=194).filter_map(evdev_usage).collect();
        let unique: std::collections::HashSet<u16> = all.iter().copied().collect();
        assert_eq!(all.len(), unique.len());
    }

    #[test]
    fn egui_key_names_are_known() {
        for usage in (0x04..=0x31).chain(0x33..=0x38).chain(0x3A..=0x45) {
            assert!(egui_key(usage).is_some(), "{usage:#x}");
        }
        for usage in 0x49..=0x52 {
            assert!(egui_key(usage).is_some(), "{usage:#x}");
        }
        assert_eq!(egui_key(0x04), Some(egui::Key::A));
    }

    #[test]
    fn key_rows() {
        for k in KEY_ROW_CHOICES {
            assert!(row_key(k).is_some(), "{k}");
        }
        let row = key_row(DEFAULT_KEY_ROW);
        assert_eq!(row.len(), 10);
        assert_eq!(row[2], ("Ctrl".into(), RowKey::Latch(0)));
        assert_eq!(
            row_key("Ctrl+Shift+T"),
            Some(RowKey::Chord(vec![0xE0, 0xE1, 0x17]))
        );
        assert_eq!(key_row("F5 nonsense  Alt+Tab").len(), 2);
    }

    #[test]
    fn hid_matches_proto_table() {
        // Every mapped key should also map to a Windows scancode (except
        // Pause, which the host sends as a virtual key).
        for key in [
            KeyCode::KeyA,
            KeyCode::Digit0,
            KeyCode::F24,
            KeyCode::NumpadEnter,
            KeyCode::SuperRight,
        ] {
            let usage = hid_usage(key).unwrap();
            assert!(oriel_proto::keys::hid_to_set1(usage).is_some(), "{key:?}");
        }
    }
}
