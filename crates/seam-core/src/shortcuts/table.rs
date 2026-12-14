//! The shortcut table: data, not code.
//!
//! One row is one meaning ("Copy") with the way each system spells it. Chords are written in
//! each system's own key names as USB HID modifiers: on a Mac `G` is Command, `A` is Option and
//! `C` is Control; on Windows and Linux `C` is Ctrl, `A` is Alt and `G` is the Windows (Super)
//! key.
//!
//! Reading a column:
//! - The first chord that is not marked [`Dir::In`] is what Seam presses on that system.
//! - Every chord that is not marked [`Dir::Out`] is recognised from a keyboard of that system.
//! - An empty column, or one with only `In` chords, means the system has no shortcut with this
//!   meaning. Seam then does not translate towards it and the keys fall back to the modifier
//!   rules ([`BASE_MAC_TO_PC`], [`BASE_PC_TO_MAC`]).
//!
//! Most rows spell out what the modifier rules give anyway (Command+C is Ctrl+C). They are kept
//! so that the list in the app is complete and so that a test pins every one of them.
//!
//! Sources are listed in [`SOURCES`]; each row names the ones it rests on. Rows without a
//! primary source say so in their note.

use seam_proto::keymap::hid;

use super::{Chord, Convention, Dir, Group, Mods, Shortcut, TAP};

const C: u8 = Mods::CTRL.0;
const S: u8 = Mods::SHIFT.0;
const A: u8 = Mods::ALT.0;
const G: u8 = Mods::GUI.0;

/// A chord that is both recognised and pressed.
const fn k(mods: u8, key: u16) -> Chord {
    Chord { mods: Mods(mods), key, dir: Dir::Both }
}
/// A chord that is recognised from that system's keyboard but never pressed there.
const fn i(mods: u8, key: u16) -> Chord {
    Chord { mods: Mods(mods), key, dir: Dir::In }
}
/// A chord that is pressed on that system but not recognised from its keyboard.
const fn o(mods: u8, key: u16) -> Chord {
    Chord { mods: Mods(mods), key, dir: Dir::Out }
}

/// What a physical modifier of a Mac keyboard holds down on a PC when no row says otherwise,
/// indexed by role (Control, Shift, Option, Command). Command is Ctrl, so every Command
/// shortcut an app defines carries over. Control stays Ctrl. Option is Alt, and the right
/// Option key is therefore AltGr on Windows layouts that have one. Nothing maps to the Windows
/// key: its tap opens the Start menu and Win+letter starts system features, so only the rows
/// below reach it.
pub const BASE_MAC_TO_PC: [Mods; 4] = [Mods::CTRL, Mods::SHIFT, Mods::ALT, Mods::CTRL];

/// What a physical modifier of a PC keyboard holds down on a Mac when no row says otherwise,
/// indexed by role (Ctrl, Shift, Alt, Windows). Ctrl is Command. Alt is Option, so AltGr
/// (right Alt) types the Mac's Option characters. The Windows key is the Mac's Control key:
/// that is how a real Control+C reaches a Mac terminal (Win+C).
pub const BASE_PC_TO_MAC: [Mods; 4] = [Mods::GUI, Mods::SHIFT, Mods::ALT, Mods::CTRL];

/// Chords a system reserves: Seam cannot press them as keys. `Some` names what Seam does
/// instead, `None` means the chord is never produced.
pub const RESERVED: &[(Convention, Chord, Option<super::Action>)] = &[
    // Windows handles Win+L itself and documents LockWorkStation as the way to lock (W1, W2).
    (Convention::Windows, k(G, hid::KEY_L), Some(super::Action::Lock)),
    // The secure attention sequence needs a service or uiAccess (W3). No row produces it.
    (Convention::Windows, k(C | A, hid::KEY_DELETE), None),
];

/// While the app switcher is held open, these keys act inside it and keep its modifier.
/// Anything else ends it. Q and Delete are left out on purpose: in the switcher they quit an
/// app or close a window.
pub const HOLD_KEYS: &[u16] = &[
    hid::KEY_LEFT_ARROW,
    hid::KEY_RIGHT_ARROW,
    hid::KEY_UP_ARROW,
    hid::KEY_DOWN_ARROW,
    hid::KEY_ESCAPE,
    hid::KEY_ENTER,
];

/// Where the conventions come from.
pub const SOURCES: &[(&str, &str)] = &[
    ("A1", "https://support.apple.com/en-us/102650 (Mac keyboard shortcuts)"),
    ("A2", "https://support.apple.com/en-us/102646 (Take a screenshot on Mac)"),
    ("A3", "https://support.apple.com/guide/safari/keyboard-and-other-shortcuts-cpsh003/mac"),
    ("A4", "https://support.apple.com/guide/mac-help/work-in-multiple-spaces-mh14112/mac"),
    ("A5", "https://support.apple.com/guide/pages/keyboard-shortcuts-tanc0ffef022/mac"),
    ("A6", "https://support.apple.com/en-us/102564 (Reload a page in Safari)"),
    ("M1", "https://support.microsoft.com/en-us/windows/keyboard-shortcuts-in-windows-dcc61a57-8ff0-cffe-9796-cb9706c75eec"),
    ("M2", "https://support.microsoft.com/en-us/microsoft-edge/keyboard-shortcuts-in-microsoft-edge-50d3edab-30d9-c7e4-21ce-37fe2713cfad"),
    ("W1", "https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-lockworkstation"),
    ("W2", "https://learn.microsoft.com/en-us/windows/powertoys/keyboard-manager (Win+L and Ctrl+Alt+Del are reserved; AltGr is Ctrl+Alt)"),
    ("W3", "https://learn.microsoft.com/en-us/windows/win32/api/sas/nf-sas-sendsas"),
    ("W4", "https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput (UIPI)"),
    ("G1", "https://help.gnome.org/users/gnome-help/stable/shell-keyboard-shortcuts.html"),
    ("G2", "https://help.gnome.org/users/gnome-help/stable/keyboard-nav.html"),
    ("G3", "https://developer.gnome.org/hig/reference/keyboard.html"),
    ("G4", "https://gitlab.gnome.org/GNOME/gsettings-desktop-schemas (org.gnome.desktop.wm.keybindings)"),
];

const fn row(
    id: &'static str,
    group: Group,
    name: &'static str,
    mac: &'static [Chord],
    pc: &'static [Chord],
    sources: &'static str,
) -> Shortcut {
    Shortcut {
        id,
        group,
        name,
        mac,
        windows: pc,
        linux: pc,
        with_shift: false,
        hold: false,
        note: "",
        sources,
    }
}

impl Shortcut {
    const fn linux(mut self, linux: &'static [Chord]) -> Self {
        self.linux = linux;
        self
    }
    /// The same row with Shift added on both sides (selection, the reverse direction).
    const fn shift(mut self) -> Self {
        self.with_shift = true;
        self
    }
    const fn hold(mut self) -> Self {
        self.hold = true;
        self
    }
    const fn note(mut self, note: &'static str) -> Self {
        self.note = note;
        self
    }
}

use Group::{Editing, Kept, System, Tabs, Text};

/// Every shortcut Seam knows by meaning.
pub const TABLE: &[Shortcut] = &[
    // ---- Editing and files -------------------------------------------------------------
    row("copy", Editing, "Copy", &[k(G, hid::KEY_C)], &[k(C, hid::KEY_C), i(C, hid::KEY_INSERT)], "A1 M1"),
    row("cut", Editing, "Cut", &[k(G, hid::KEY_X)], &[k(C, hid::KEY_X), i(S, hid::KEY_DELETE)], "A1 M1"),
    row("paste", Editing, "Paste", &[k(G, hid::KEY_V)], &[k(C, hid::KEY_V), i(S, hid::KEY_INSERT)], "A1 M1"),
    row(
        "paste_plain",
        Editing,
        "Paste without formatting",
        &[k(A | S | G, hid::KEY_V), i(S | G, hid::KEY_V)],
        &[k(C | S, hid::KEY_V)],
        "A1 M1 M2 G1",
    )
    .note("On Windows this works in apps that support it."),
    row("undo", Editing, "Undo", &[k(G, hid::KEY_Z)], &[k(C, hid::KEY_Z)], "A1 M1"),
    row("redo", Editing, "Redo", &[k(S | G, hid::KEY_Z)], &[k(C, hid::KEY_Y), i(C | S, hid::KEY_Z)], "A1 M1 G3")
        .linux(&[k(C | S, hid::KEY_Z), i(C, hid::KEY_Y)]),
    row("select_all", Editing, "Select all", &[k(G, hid::KEY_A)], &[k(C, hid::KEY_A)], "A1 M1"),
    row("save", Editing, "Save", &[k(G, hid::KEY_S)], &[k(C, hid::KEY_S)], "A1 M1"),
    row("open", Editing, "Open", &[k(G, hid::KEY_O)], &[k(C, hid::KEY_O)], "A1 M1"),
    row("new", Editing, "New", &[k(G, hid::KEY_N)], &[k(C, hid::KEY_N)], "A1 M1"),
    row("print", Editing, "Print", &[k(G, hid::KEY_P)], &[k(C, hid::KEY_P)], "A1 M1"),
    row("find", Editing, "Find", &[k(G, hid::KEY_F)], &[k(C, hid::KEY_F)], "A1 M1"),
    row("find_next", Editing, "Find next", &[k(G, hid::KEY_G)], &[k(C, hid::KEY_G)], "A1 M2")
        .shift()
        .note("With Shift: find previous. F3 is not translated: apps use it for other things."),
    row("quit", Editing, "Quit the app", &[k(G, hid::KEY_Q)], &[k(A, hid::KEY_F4)], "A1 M1 G3")
        .linux(&[k(C, hid::KEY_Q), i(A, hid::KEY_F4)])
        .note("Alt+F4 closes one window; Command+Q quits the app with all its windows."),
    // ---- Tabs and pages -----------------------------------------------------------------
    row("close_tab", Tabs, "Close window or tab", &[k(G, hid::KEY_W)], &[k(C, hid::KEY_W), i(C, hid::KEY_F4)], "A1 M1 M2"),
    row("new_tab", Tabs, "New tab", &[k(G, hid::KEY_T)], &[k(C, hid::KEY_T)], "A1 M1 M2"),
    row("reopen_tab", Tabs, "Reopen closed tab", &[k(S | G, hid::KEY_T)], &[k(C | S, hid::KEY_T)], "A3 M2"),
    row("next_tab", Tabs, "Next tab", &[k(C, hid::KEY_TAB), i(S | G, hid::KEY_RIGHT_BRACKET)], &[k(C, hid::KEY_TAB), i(C, hid::KEY_PAGE_DOWN)], "A3 M1 M2"),
    row("prev_tab", Tabs, "Previous tab", &[k(C | S, hid::KEY_TAB), i(S | G, hid::KEY_LEFT_BRACKET)], &[k(C | S, hid::KEY_TAB), i(C, hid::KEY_PAGE_UP)], "A3 M2"),
    row("refresh", Tabs, "Reload", &[k(G, hid::KEY_R)], &[k(C, hid::KEY_R)], "A6 M1 M2")
        .shift()
        .note("With Shift: reload without the cache. F5 alone is not translated: apps use it for other things."),
    row("hard_refresh", Tabs, "Reload without the cache", &[o(S | G, hid::KEY_R)], &[i(C, hid::KEY_F5)], "M2")
        .note("Command+F5 would switch VoiceOver on."),
    row("address_bar", Tabs, "Address bar", &[k(G, hid::KEY_L)], &[k(C, hid::KEY_L), i(A, hid::KEY_D)], "A3 M1 M2"),
    row("back", Tabs, "Back", &[o(G, hid::KEY_LEFT_BRACKET)], &[i(A, hid::KEY_LEFT_ARROW)], "A3 M1 M2")
        .note("From a PC keyboard only: on a Mac, Command+[ is also 'indent less' in editors."),
    row("forward", Tabs, "Forward", &[o(G, hid::KEY_RIGHT_BRACKET)], &[i(A, hid::KEY_RIGHT_ARROW)], "A3 M1 M2")
        .note("From a PC keyboard only."),
    row("zoom_in", Tabs, "Zoom in", &[k(G, hid::KEY_EQUAL)], &[k(C, hid::KEY_EQUAL)], "A3 M2").shift(),
    row("zoom_out", Tabs, "Zoom out", &[k(G, hid::KEY_MINUS)], &[k(C, hid::KEY_MINUS)], "A3 M2"),
    row("zoom_reset", Tabs, "Actual size", &[k(G, hid::KEY_0)], &[k(C, hid::KEY_0)], "A5 M2"),
    // ---- Moving in text -----------------------------------------------------------------
    row("word_left", Text, "Word left", &[k(A, hid::KEY_LEFT_ARROW)], &[k(C, hid::KEY_LEFT_ARROW)], "A1 M1").shift(),
    row("word_right", Text, "Word right", &[k(A, hid::KEY_RIGHT_ARROW)], &[k(C, hid::KEY_RIGHT_ARROW)], "A1 M1").shift(),
    row("line_start", Text, "Start of line", &[k(G, hid::KEY_LEFT_ARROW)], &[k(0, hid::KEY_HOME)], "A1 M1")
        .shift()
        .note("In a Mac browser, outside a text field, Command+Left goes back a page."),
    row("line_end", Text, "End of line", &[k(G, hid::KEY_RIGHT_ARROW)], &[k(0, hid::KEY_END)], "A1 M1")
        .shift()
        .note("In a Mac browser, outside a text field, Command+Right goes forward a page."),
    row("doc_start", Text, "Start of document", &[k(G, hid::KEY_UP_ARROW)], &[k(C, hid::KEY_HOME)], "A1 M1").shift(),
    row("doc_end", Text, "End of document", &[k(G, hid::KEY_DOWN_ARROW)], &[k(C, hid::KEY_END)], "A1 M1").shift(),
    row("para_up", Text, "Paragraph up", &[k(A, hid::KEY_UP_ARROW)], &[k(C, hid::KEY_UP_ARROW)], "A1 M1").shift(),
    row("para_down", Text, "Paragraph down", &[k(A, hid::KEY_DOWN_ARROW)], &[k(C, hid::KEY_DOWN_ARROW)], "A1 M1").shift(),
    row("delete_word_back", Text, "Delete word to the left", &[k(A, hid::KEY_BACKSPACE)], &[k(C, hid::KEY_BACKSPACE)], "A1 M1"),
    row("delete_word_forward", Text, "Delete word to the right", &[k(A, hid::KEY_DELETE)], &[k(C, hid::KEY_DELETE)], "A5 M1"),
    row("delete_to_line_start", Text, "Delete to the start of the line", &[k(G, hid::KEY_BACKSPACE)], &[], "")
        .note("Not translated: Windows and Linux have no shortcut for it, and in Finder it moves files to the Trash. It deletes one word instead. No primary source."),
    // ---- System -------------------------------------------------------------------------
    row("app_switcher", System, "Switch apps", &[k(G, hid::KEY_TAB)], &[k(A, hid::KEY_TAB)], "A1 M1 G4")
        .linux(&[k(A, hid::KEY_TAB), i(G, hid::KEY_TAB)])
        .shift()
        .hold()
        .note("Hold the modifier and press Tab again; Shift goes backwards; arrows, Enter and Esc work while it is open."),
    row("app_windows", System, "Switch windows of one app", &[k(G, hid::KEY_GRAVE)], &[i(A, hid::KEY_GRAVE)], "A1 G4")
        .linux(&[k(A, hid::KEY_GRAVE), i(G, hid::KEY_GRAVE)])
        .shift()
        .hold()
        .note("Windows has no such shortcut, so a Mac keyboard cannot do this on Windows."),
    row("launcher", System, "Search and launch", &[k(G, hid::KEY_SPACE)], &[k(G, TAP), i(G, hid::KEY_S), i(C, hid::KEY_ESCAPE)], "A1 M1 G1")
        .linux(&[k(G, TAP)])
        .note("On a PC keyboard: press and release the Windows key alone."),
    row("lock", System, "Lock the screen", &[k(C | G, hid::KEY_Q)], &[k(G, hid::KEY_L)], "A1 M1 W1 W2 G1")
        .note("A Windows PC locks itself when Win+L is pressed on its own keyboard; Seam cannot stop that."),
    row("screenshot_full", System, "Screenshot of the screen", &[k(S | G, hid::KEY_3)], &[k(G, hid::KEY_PRINT_SCREEN)], "A2 M1 G1")
        .linux(&[k(S, hid::KEY_PRINT_SCREEN)]),
    row("screenshot_area", System, "Screenshot of an area", &[k(S | G, hid::KEY_4)], &[k(S | G, hid::KEY_S)], "A2 M1 G1")
        .linux(&[o(0, hid::KEY_PRINT_SCREEN)]),
    row("screenshot_tool", System, "Screenshot tool", &[k(S | G, hid::KEY_5)], &[k(0, hid::KEY_PRINT_SCREEN)], "A2 M1 G1")
        .note("What Print Screen does on Windows depends on the Windows version and its settings."),
    row("emoji", System, "Emoji picker", &[k(C | G, hid::KEY_SPACE)], &[k(G, hid::KEY_PERIOD), i(G, hid::KEY_SEMICOLON)], "A1 M1")
        .linux(&[])
        .note("Not translated to Linux: its emoji shortcut depends on the app."),
    row("minimise", System, "Minimise the window", &[k(G, hid::KEY_M)], &[k(G, hid::KEY_DOWN_ARROW)], "A1 M1 G4")
        .linux(&[k(G, hid::KEY_H)])
        .note("On Windows a maximised window is restored first."),
    row("show_desktop", System, "Show the desktop", &[o(0, hid::KEY_F11), i(G, hid::KEY_F3)], &[k(G, hid::KEY_D)], "A1 M1 G4")
        .linux(&[])
        .note("Linux desktops have no default for it."),
    row("task_manager", System, "Task Manager / Force Quit", &[k(A | G, hid::KEY_ESCAPE)], &[k(C | S, hid::KEY_ESCAPE)], "A1 M1")
        .linux(&[]),
    row("fullscreen", System, "Full screen", &[k(C | G, hid::KEY_F)], &[k(0, hid::KEY_F11)], "A1 M2 G2"),
    row("mission_control", System, "All windows", &[k(C, hid::KEY_UP_ARROW)], &[k(G, hid::KEY_TAB)], "A1 M1")
        .linux(&[]),
    row("desktop_left", System, "Desktop to the left", &[k(C, hid::KEY_LEFT_ARROW)], &[k(C | G, hid::KEY_LEFT_ARROW)], "A4 M1")
        .linux(&[]),
    row("desktop_right", System, "Desktop to the right", &[k(C, hid::KEY_RIGHT_ARROW)], &[k(C | G, hid::KEY_RIGHT_ARROW)], "A4 M1")
        .linux(&[]),
    // ---- Kept as they are ---------------------------------------------------------------
    // A PC keyboard's Ctrl is Command on the Mac. For these chords that would start something
    // else, so the Mac gets its Control key instead and the app sees what it expects.
    row("keep_ctrl_space", Kept, "Ctrl+Space", &[o(C, hid::KEY_SPACE)], &[i(C, hid::KEY_SPACE)], "A1")
        .note("Stays Control+Space (code completion, input source). Command+Space would open Spotlight."),
    row("keep_ctrl_grave", Kept, "Ctrl+`", &[o(C, hid::KEY_GRAVE)], &[i(C, hid::KEY_GRAVE)], "A1")
        .note("Stays Control+` (terminal panel in editors). Command+` would switch windows."),
    row("keep_ctrl_q", Kept, "Ctrl+Q", &[o(C, hid::KEY_Q)], &[i(C, hid::KEY_Q)], "A1")
        .linux(&[])
        .note("Stays Control+Q from a Windows keyboard: there it is not 'quit', and Command+Q would quit the app."),
    row("keep_ctrl_shift_q", Kept, "Ctrl+Shift+Q", &[o(C | S, hid::KEY_Q)], &[i(C | S, hid::KEY_Q)], "A1")
        .note("Stays Control+Shift+Q. Command+Shift+Q would log out."),
    row("keep_ctrl_alt_q", Kept, "Ctrl+Alt+Q", &[o(C | A, hid::KEY_Q)], &[i(C | A, hid::KEY_Q)], "A1"),
    row("keep_ctrl_alt_shift_q", Kept, "Ctrl+Alt+Shift+Q", &[o(C | A | S, hid::KEY_Q)], &[i(C | A | S, hid::KEY_Q)], "A1")
        .note("Command+Option+Shift+Q would log out at once."),
    row("keep_ctrl_shift_3", Kept, "Ctrl+Shift+3", &[o(C | S, hid::KEY_3)], &[i(C | S, hid::KEY_3)], "A2")
        .note("Stays Control+Shift+3 (number formats in spreadsheets). Command+Shift+3 would take a screenshot."),
    row("keep_ctrl_shift_4", Kept, "Ctrl+Shift+4", &[o(C | S, hid::KEY_4)], &[i(C | S, hid::KEY_4)], "A2"),
    row("keep_ctrl_shift_5", Kept, "Ctrl+Shift+5", &[o(C | S, hid::KEY_5)], &[i(C | S, hid::KEY_5)], "A2"),
];

/// Shortcuts that are deliberately left alone, for the app and the documents. Rows of the
/// table with an empty side are added to this list by [`super::describe`].
pub const NOT_TRANSLATED: &[(&str, &str)] = &[
    ("Ctrl+Alt+Del", "Windows keeps it for itself; no program can press it."),
    ("Anything at a Windows sign-in or 'Run as administrator' prompt", "Windows does not accept keys from other programs there."),
    ("F-keys on their own (F2, F3, F5…)", "Apps give them their own meaning, so they are sent as they are. F11 is the exception: full screen."),
    ("Page Up, Page Down, forward Delete", "The same keys exist on both systems and are sent as they are."),
    ("Delete a file (Delete / Command+Backspace)", "The same keys do something else in text, so Seam does not guess."),
    ("Windows-key shortcuts from a Mac keyboard", "A Mac keyboard has no key for it. The ones listed above have their own Mac shortcut."),
    ("Snapping windows (Win+Arrow)", "The Mac has no shortcut for it that a keyboard can press."),
    ("AltGr and Option with letters", "They type characters, so they are never treated as shortcuts."),
];
