// src/ui/keys.rs — Commands, their key combinations, and matching of key presses
use std::collections::{BTreeMap, HashMap};

use gtk4::{gdk, glib};
use gtk4::prelude::*;

use crate::config::KeyBinding;

pub struct Command {
    /// Name of the window action, also used in thunder.toml.
    pub action: &'static str,
    pub keys: &'static [&'static str],
    pub label: &'static str,
    pub group: &'static str,
}

const fn cmd(group: &'static str, action: &'static str, keys: &'static [&'static str], label: &'static str) -> Command {
    Command { action, keys, label, group }
}

const GO: &str = "Navigation";
const TABS: &str = "Tabs and windows";
const FILES: &str = "Files";
const SELECT: &str = "Selection";
const VIEW: &str = "View";
const TOOLS: &str = "Tools";

pub const COMMANDS: &[Command] = &[
    cmd(GO, "open", &["Ctrl+O", "Alt+Down"], "Open the selected items"),
    cmd(GO, "back", &["Alt+Left"], "Back"),
    cmd(GO, "forward", &["Alt+Right"], "Forward"),
    cmd(GO, "up", &["Alt+Up", "BackSpace"], "Up to the parent folder"),
    cmd(GO, "home", &["Alt+Home"], "Home folder"),
    cmd(GO, "edit-path", &["Ctrl+L"], "Type a path"),
    cmd(GO, "filter", &["Ctrl+F"], "Filter this folder"),
    cmd(GO, "search", &["Ctrl+Shift+F"], "Search in subfolders"),
    cmd(GO, "reload", &["F5"], "Reload"),
    cmd(GO, "bookmark", &["Ctrl+D"], "Bookmark this folder"),
    cmd(GO, "connect-server", &[], "Connect to a server"),
    cmd(TABS, "new-tab", &["Ctrl+T"], "New tab"),
    cmd(TABS, "close-tab", &["Ctrl+W"], "Close tab"),
    cmd(TABS, "reopen-tab", &[], "Reopen the last closed tab"),
    cmd(TABS, "next-tab", &["Ctrl+Page_Down", "Ctrl+Tab"], "Next tab"),
    cmd(TABS, "previous-tab", &["Ctrl+Page_Up", "Ctrl+Shift+Tab"], "Previous tab"),
    cmd(TABS, "open-in-tab", &["Ctrl+Return"], "Open the selected folders in tabs"),
    cmd(TABS, "open-in-window", &["Shift+Return"], "Open the selected folder in a window"),
    cmd(TABS, "new-window", &["Ctrl+N"], "New window"),
    cmd(TABS, "close-window", &["Ctrl+Shift+W"], "Close window"),
    cmd(TABS, "quit", &["Ctrl+Q"], "Quit"),
    cmd(FILES, "new-folder", &["Ctrl+Shift+N"], "New folder"),
    cmd(FILES, "new-file", &[], "New empty file"),
    cmd(FILES, "copy", &["Ctrl+C", "Ctrl+Insert"], "Copy"),
    cmd(FILES, "cut", &["Ctrl+X"], "Cut"),
    cmd(FILES, "paste", &["Ctrl+V", "Shift+Insert"], "Paste"),
    cmd(FILES, "paste-link", &["Ctrl+Shift+V"], "Paste as links"),
    cmd(FILES, "copy-path", &["Ctrl+Shift+C"], "Copy the path as text"),
    cmd(FILES, "duplicate", &["Ctrl+Shift+D"], "Duplicate"),
    cmd(FILES, "link", &[], "Create a link"),
    cmd(FILES, "rename", &["F2"], "Rename; several items open the bulk renamer"),
    cmd(FILES, "bulk-rename", &["Ctrl+R"], "Bulk rename"),
    cmd(FILES, "trash", &["Delete"], "Move to the trash"),
    cmd(FILES, "delete", &["Shift+Delete"], "Delete permanently"),
    cmd(FILES, "restore", &[], "Restore from the trash"),
    cmd(FILES, "empty-trash", &[], "Empty the trash"),
    cmd(FILES, "undo", &["Ctrl+Z"], "Undo"),
    cmd(FILES, "redo", &["Ctrl+Shift+Z", "Ctrl+Y"], "Redo"),
    cmd(FILES, "compress", &[], "Create an archive"),
    cmd(FILES, "extract", &[], "Extract here"),
    cmd(FILES, "extract-to", &[], "Extract to another folder"),
    cmd(FILES, "copy-to-other-pane", &["Shift+F5"], "Copy to the other pane"),
    cmd(FILES, "move-to-other-pane", &["Shift+F6"], "Move to the other pane"),
    cmd(FILES, "shelve", &["Ctrl+B"], "Put the selected items on the shelf"),
    cmd(FILES, "shelf-copy", &["Ctrl+Shift+B"], "Copy what is on the shelf to this folder"),
    cmd(FILES, "shelf-move", &[], "Move what is on the shelf to this folder"),
    cmd(FILES, "shelf-clear", &[], "Clear the shelf"),
    cmd(FILES, "properties", &["Alt+Return"], "Properties"),
    cmd(SELECT, "select-all", &["Ctrl+A"], "Select everything"),
    cmd(SELECT, "select-none", &["Ctrl+Shift+A"], "Select nothing"),
    cmd(SELECT, "invert-selection", &["Ctrl+Shift+I"], "Invert the selection"),
    cmd(SELECT, "select-pattern", &["Ctrl+S"], "Select by pattern"),
    cmd(VIEW, "view-list", &["Ctrl+1"], "List view"),
    cmd(VIEW, "view-grid", &["Ctrl+2"], "Icon view"),
    cmd(VIEW, "view-compact", &["Ctrl+3"], "Compact view"),
    cmd(VIEW, "zoom-in", &["Ctrl+plus", "Ctrl+equal"], "Larger icons"),
    cmd(VIEW, "zoom-out", &["Ctrl+minus"], "Smaller icons"),
    cmd(VIEW, "zoom-reset", &["Ctrl+0"], "Normal icon size"),
    cmd(VIEW, "show-hidden", &["Ctrl+H"], "Show hidden files"),
    cmd(VIEW, "split", &["F3"], "Two panes"),
    cmd(VIEW, "switch-pane", &["Tab", "F6"], "Go to the other pane"),
    cmd(VIEW, "preview", &["space"], "Preview panel"),
    cmd(VIEW, "sidebar", &["F9"], "Sidebar"),
    cmd(VIEW, "terminal", &["F4"], "Terminal"),
    cmd(VIEW, "appearance", &[], "Theme, colors and sizes"),
    cmd(TOOLS, "vim-mode", &[], "Vim keys"),
    cmd(TOOLS, "custom-actions", &[], "Edit custom actions"),
    cmd(TOOLS, "menu", &["F10"], "Main menu"),
    cmd(TOOLS, "context-menu", &["Menu", "Shift+F10"], "Menu for the selected items"),
    cmd(TOOLS, "shortcuts", &["F1"], "Keyboard shortcuts"),
    cmd(TOOLS, "about", &[], "About Thunder"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Accel {
    key: gdk::Key,
    mods: gdk::ModifierType,
}

const MODS: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK
    .union(gdk::ModifierType::SHIFT_MASK)
    .union(gdk::ModifierType::ALT_MASK)
    .union(gdk::ModifierType::SUPER_MASK);

impl Accel {
    /// Reads "Ctrl+Shift+N" as well as GTK's "<Ctrl><Shift>n".
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().replace('<', "").replace('>', "+");
        // The key itself may be a plus sign.
        let (mods_text, key_text) = match text.strip_suffix("++") {
            Some(m) => (m, "plus"),
            None => text.rsplit_once('+').unwrap_or(("", &text)),
        };
        let mut mods = gdk::ModifierType::empty();
        for m in mods_text.split('+').map(str::trim).filter(|m| !m.is_empty()) {
            mods |= match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "primary" => gdk::ModifierType::CONTROL_MASK,
                "shift" => gdk::ModifierType::SHIFT_MASK,
                "alt" | "mod1" => gdk::ModifierType::ALT_MASK,
                "super" | "meta" | "win" => gdk::ModifierType::SUPER_MASK,
                _ => return None,
            };
        }
        let key_text = key_text.trim();
        let mut chars = key_text.chars();
        let key = match (chars.next(), chars.next()) {
            (Some(c), None) => gdk::Key::from_name(c.to_string()).unwrap_or_else(|| {
                // Safe for every character, such as "." or "/".
                unsafe { glib::translate::from_glib(gdk::unicode_to_keyval(c as u32)) }
            }),
            (Some(_), _) => {
                let name = match key_text.to_ascii_lowercase().as_str() {
                    "enter" => "Return".to_string(),
                    "esc" => "Escape".into(),
                    "del" => "Delete".into(),
                    "backspace" => "BackSpace".into(),
                    "pageup" => "Page_Up".into(),
                    "pagedown" => "Page_Down".into(),
                    "space" => "space".into(),
                    _ => key_text.to_string(),
                };
                let mut capital = name.clone();
                capital[..1].make_ascii_uppercase();
                gdk::Key::from_name(&name).or_else(|| gdk::Key::from_name(capital))?
            }
            _ => return None,
        };
        Some(Self::from_event(key, mods))
    }

    /// Brings keys that mean the same into one form.
    pub fn from_event(key: gdk::Key, mods: gdk::ModifierType) -> Self {
        use gdk::Key as K;
        let key = match key.to_lower() {
            K::ISO_Left_Tab => K::Tab,
            K::KP_Enter | K::ISO_Enter => K::Return,
            K::KP_Add => K::plus,
            K::KP_Subtract => K::minus,
            K::KP_0 => K::_0,
            K::KP_1 => K::_1,
            K::KP_2 => K::_2,
            K::KP_3 => K::_3,
            K::KP_Delete => K::Delete,
            K::KP_Insert => K::Insert,
            K::KP_Left => K::Left,
            K::KP_Right => K::Right,
            K::KP_Up => K::Up,
            K::KP_Down => K::Down,
            K::KP_Home => K::Home,
            K::KP_End => K::End,
            K::KP_Page_Up => K::Page_Up,
            K::KP_Page_Down => K::Page_Down,
            other => other,
        };
        Self { key, mods: mods & MODS }
    }

    /// Text for people, such as "Ctrl+Shift+N".
    pub fn label(&self) -> String {
        let mut out = String::new();
        for (m, name) in [
            (gdk::ModifierType::CONTROL_MASK, "Ctrl+"),
            (gdk::ModifierType::SHIFT_MASK, "Shift+"),
            (gdk::ModifierType::ALT_MASK, "Alt+"),
            (gdk::ModifierType::SUPER_MASK, "Super+"),
        ] {
            if self.mods.contains(m) {
                out.push_str(name);
            }
        }
        let name = self.key.name().map(|n| n.to_string()).unwrap_or_default();
        out.push_str(&match (name.as_str(), self.key.to_unicode()) {
            ("space", _) => "Space".into(),
            ("Return", _) => "Enter".into(),
            ("BackSpace", _) => "Backspace".into(),
            (n, Some(c)) if !c.is_control() && n.len() != 1 => c.to_string(),
            (n, _) if n.len() == 1 => n.to_uppercase(),
            (n, _) => n.replace('_', " "),
        });
        out
    }

    /// The form GTK menus understand.
    pub fn gtk_name(&self) -> String {
        let mut out = String::new();
        for (m, name) in [
            (gdk::ModifierType::CONTROL_MASK, "<Control>"),
            (gdk::ModifierType::SHIFT_MASK, "<Shift>"),
            (gdk::ModifierType::ALT_MASK, "<Alt>"),
            (gdk::ModifierType::SUPER_MASK, "<Super>"),
        ] {
            if self.mods.contains(m) {
                out.push_str(name);
            }
        }
        out + self.key.name().unwrap_or_default().as_str()
    }

    fn is_function_key(&self) -> bool {
        self.key.name().is_some_and(|n| n.len() > 1 && n.starts_with('F') && n[1..].parse::<u8>().is_ok())
    }

    /// Whether this is a key such as Space, Enter or Delete that a focused button or list needs
    /// itself.
    pub fn is_plain(&self) -> bool {
        !self.is_function_key() && !self.mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK)
    }

    /// Whether a text field needs this combination itself.
    pub fn edits_text(&self) -> bool {
        use gdk::Key as K;
        let command = self.mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
        let editing = [
            K::a, K::c, K::v, K::x, K::z, K::y, K::BackSpace, K::Delete, K::Insert, K::Left, K::Right,
            K::Up, K::Down, K::Home, K::End, K::Return, K::Tab, K::Menu, K::period, K::semicolon,
        ];
        !self.is_function_key() && (!command || (editing.contains(&self.key) && !self.mods.contains(gdk::ModifierType::ALT_MASK)))
    }
}

/// Which key combination runs which command.
#[derive(Default)]
pub struct KeyMap {
    commands: HashMap<Accel, &'static str>,
    accels: HashMap<&'static str, Vec<Accel>>,
}

impl KeyMap {
    /// Applies the user's changes to the defaults. The second value lists what is wrong in them.
    pub fn new(changes: &BTreeMap<String, KeyBinding>) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let mut map = Self::default();
        for (name, binding) in changes {
            let Some(c) = COMMANDS.iter().find(|c| c.action == name) else {
                problems.push(format!("[shortcuts]: there is no command named \"{name}\""));
                continue;
            };
            map.accels.insert(c.action, Vec::new());
            for text in binding.keys().iter().filter(|k| !k.trim().is_empty()) {
                let Some(accel) = Accel::parse(text) else {
                    problems.push(format!("[shortcuts]: \"{text}\" is not a key combination"));
                    continue;
                };
                map.accels.entry(c.action).or_default().push(accel);
                if let Some(other) = map.commands.insert(accel, c.action) {
                    problems.push(format!("[shortcuts]: {text} is set for both {other} and {name}"));
                }
            }
        }
        for c in COMMANDS {
            if map.accels.contains_key(c.action) {
                continue;
            }
            for accel in c.keys.iter().map(|k| Accel::parse(k).expect("built-in key combinations are valid")) {
                // A combination the user gave to another command is no longer this one's.
                if let std::collections::hash_map::Entry::Vacant(free) = map.commands.entry(accel) {
                    free.insert(c.action);
                    map.accels.entry(c.action).or_default().push(accel);
                }
            }
        }
        (map, problems)
    }

    pub fn command(&self, accel: Accel) -> Option<&'static str> {
        self.commands.get(&accel).copied()
    }

    pub fn accels(&self, action: &str) -> &[Accel] {
        self.accels.get(action).map_or(&[], Vec::as_slice)
    }

    /// Adds the main key combination to a tooltip.
    pub fn tooltip(&self, text: &str, action: &str) -> String {
        match self.accels(action).first() {
            Some(a) => format!("{text} ({})", a.label()),
            None => text.to_string(),
        }
    }
}

/// The combinations a key press may stand for, most exact first.
pub fn candidates(ctl: &gtk4::EventControllerKey, key: gdk::Key, code: u32, mods: gdk::ModifierType) -> Vec<Accel> {
    let mut out = vec![Accel::from_event(key, mods)];
    let printable = key.to_unicode();
    if printable.is_some_and(|c| !c.is_alphabetic()) && mods.contains(gdk::ModifierType::SHIFT_MASK) {
        // "+" needs Shift on many keyboards.
        out.push(Accel::from_event(key, mods - gdk::ModifierType::SHIFT_MASK));
    }
    if printable.is_some_and(|c| !c.is_ascii()) {
        // On a Cyrillic or Greek layout, Ctrl+С has to work like Ctrl+C.
        if let Some(keys) = ctl.widget().and_then(|w| w.display().map_keycode(code)) {
            let latin = keys.into_iter().filter(|(k, v)| k.level() == 0 && v.to_unicode().is_some_and(|c| c.is_ascii()));
            out.extend(latin.map(|(_, v)| Accel::from_event(v, mods)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(s: &str) -> String {
        Accel::parse(s).map(|a| a.label()).unwrap_or_default()
    }

    #[test]
    fn both_ways_to_write_keys_mean_the_same() {
        assert_eq!(Accel::parse("Ctrl+Shift+N"), Accel::parse("<Ctrl><Shift>n"));
        assert_eq!(Accel::parse("Ctrl++"), Accel::parse("Ctrl+plus"));
        assert_eq!(Accel::parse("ctrl + enter"), Accel::parse("<Control>Return"));
        assert_eq!(label("<Primary>Page_Up"), "Ctrl+Page Up");
        assert_eq!(label("Ctrl+plus"), "Ctrl++");
        assert_eq!(label("alt+backspace"), "Alt+Backspace");
        assert_eq!(label("space"), "Space");
        assert_eq!(label("f5"), "F5");
        for bad in ["", "Ctrl+", "Hyper+X", "Ctrl+Nonsense"] {
            assert_eq!(Accel::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn users_can_change_keys() {
        let (map, problems) = KeyMap::new(&BTreeMap::new());
        assert!(problems.is_empty());
        assert_eq!(map.command(Accel::parse("F2").unwrap()), Some("rename"));

        let changes = BTreeMap::from([
            ("reload".to_string(), KeyBinding::Many(vec!["F5".into(), "Ctrl+R".into()])),
            ("trash".into(), KeyBinding::One("".into())),
            ("fly".into(), KeyBinding::One("F7".into())),
        ]);
        let (map, problems) = KeyMap::new(&changes);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(map.command(Accel::parse("Ctrl+R").unwrap()), Some("reload"));
        assert!(map.accels("bulk-rename").is_empty());
        assert_eq!(map.command(Accel::parse("Delete").unwrap()), None);
    }

    #[test]
    fn default_keys_do_not_clash() {
        let mut seen = std::collections::HashSet::new();
        for c in COMMANDS {
            for k in c.keys {
                assert!(seen.insert(Accel::parse(k).unwrap()), "{k} is used twice");
            }
        }
    }

    #[test]
    fn text_fields_keep_their_editing_keys() {
        let edits = |s: &str| Accel::parse(s).unwrap().edits_text();
        assert!(edits("Ctrl+C") && edits("BackSpace") && edits("space") && edits("Delete") && edits("Tab"));
        assert!(!edits("F5") && !edits("Ctrl+T") && !edits("Alt+Left") && !edits("Ctrl+L"));
    }
}
