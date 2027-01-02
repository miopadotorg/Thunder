// src/ui/menu.rs — Context menus
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib, Align, Box as GtkBox, Orientation, PopoverMenu, PopoverMenuFlags, Widget};

use crate::config::folder_colors::FOLDER_SWATCHES;
use crate::fs::archive::detect_archive_format;
use crate::fs::{desktop, FileEntry, FileKind};
use crate::ui::cells::Column;
use crate::ui::context::AppContext;
use crate::ui::location::Location;
use crate::ui::make_swatch_button;

/// Shows a menu at a point of `parent`. It is removed completely when it closes.
pub fn popup(parent: &impl IsA<Widget>, menu: &gio::Menu, x: f64, y: f64) -> PopoverMenu {
    let pop = PopoverMenu::from_model_full(menu, PopoverMenuFlags::NESTED);
    pop.set_parent(parent);
    pop.set_has_arrow(false);
    pop.set_halign(Align::Start);
    pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    let focus = parent.root().and_then(|r| r.focus()).map(|f| f.downgrade());
    pop.connect_closed(move |p| {
        // GTK would give the focus to the first button it finds.
        if let Some(f) = focus.as_ref().and_then(|f| f.upgrade()) {
            f.grab_focus();
        }
        // The chosen item still has to find its action through the parent.
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    pop
}

/// A menu item with an own widget in its place, added later by `add_color_row`.
pub fn color_item() -> gio::MenuItem {
    let item = gio::MenuItem::new(None, None);
    item.set_attribute_value("custom", Some(&"colors".to_variant()));
    item
}

/// Buttons that give folders a color.
pub fn add_color_row(ctx: &AppContext, pop: &PopoverMenu, paths: Vec<PathBuf>) {
    let row = GtkBox::new(Orientation::Horizontal, 4);
    row.set_margin_start(8);
    row.set_margin_end(8);
    row.set_margin_top(2);
    row.set_margin_bottom(2);
    let current = paths.first().and_then(|p| ctx.folder_colors.explicit_swatch(p)).map(|s| s.id);
    let paths = Rc::new(paths);
    let on_click = |b: &gtk4::Button, id: Option<&'static str>| {
        let (ctx, paths, pop) = (ctx.clone(), paths.clone(), pop.downgrade());
        b.connect_clicked(move |_| {
            ctx.set_folder_color(&paths, id);
            if let Some(p) = pop.upgrade() {
                p.popdown();
            }
        });
    };
    for s in FOLDER_SWATCHES {
        let b = make_swatch_button(s.label, s.rgb, current == Some(s.id), &ctx.icons);
        on_click(&b, Some(s.id));
        row.append(&b);
    }
    let reset = gtk4::Button::from_icon_name("edit-clear-symbolic");
    reset.set_has_frame(false);
    reset.add_css_class("thunder-swatch-btn");
    reset.set_tooltip_text(Some("No color"));
    on_click(&reset, None);
    row.append(&reset);
    pop.add_child(&row, "colors");
}

struct Section<'a> {
    ctx: &'a AppContext,
    menu: gio::Menu,
}

impl Section<'_> {
    /// An item for a window command, with its key combination.
    fn cmd(&self, label: &str, action: &str) -> &Self {
        let item = gio::MenuItem::new(Some(label), Some(&format!("win.{action}")));
        if let Some(accel) = self.ctx.keys.accels(action).first() {
            item.set_attribute_value("accel", Some(&accel.gtk_name().to_variant()));
        }
        self.menu.append_item(&item);
        self
    }

    fn cmd_if(&self, show: bool, label: &str, action: &str) -> &Self {
        if show { self.cmd(label, action) } else { self }
    }

    fn with(&self, label: &str, action: &str, value: &str) -> &Self {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(&format!("win.{action}")), Some(&value.to_variant()));
        self.menu.append_item(&item);
        self
    }
}

struct Builder<'a> {
    ctx: &'a AppContext,
    menu: gio::Menu,
}

impl<'a> Builder<'a> {
    fn section(&self) -> Section<'a> {
        let menu = gio::Menu::new();
        self.menu.append_section(None, &menu);
        Section { ctx: self.ctx, menu }
    }
}

/// GTK takes an underscore in a label for a shortcut mark.
fn plain(text: &str) -> String {
    text.replace('_', "__")
}

/// What the menu of a pane is about.
pub struct PaneMenu<'a> {
    pub location: &'a Location,
    /// The folder shown, as an entry; for custom actions without a selection.
    pub here: Option<FileEntry>,
    pub selected: &'a [Rc<FileEntry>],
    pub searching: bool,
    pub split: bool,
    /// Names and paths of the user's templates.
    pub templates: &'a [(String, PathBuf)],
}

pub fn pane_menu(ctx: &AppContext, m: &PaneMenu) -> gio::Menu {
    let b = Builder { ctx, menu: gio::Menu::new() };
    let one = m.selected.len() == 1;
    let none = m.selected.is_empty();
    let all_dirs = !none && m.selected.iter().all(|e| e.is_dir);
    match m.location {
        Location::Trash if none => {
            b.section().cmd("Select All", "select-all");
            b.section().cmd("Empty Trash…", "empty-trash");
        }
        Location::Trash => {
            b.section().cmd("Open", "open");
            b.section().cmd("Restore", "restore").cmd("Delete Permanently…", "delete");
            b.section().cmd("Copy", "copy");
            b.section().cmd("Properties", "properties");
        }
        Location::Archive { .. } if none => {
            b.section().cmd("Extract Here", "extract").cmd("Extract To…", "extract-to");
            b.section().cmd("Select All", "select-all").cmd("Reload", "reload");
        }
        Location::Archive { .. } => {
            b.section().cmd("Open", "open");
            b.section().cmd("Copy", "copy").cmd("Extract Selected To…", "extract-selected");
            b.section().cmd("Properties", "properties");
        }
        Location::Dir(_) if none => background_menu(&b, m),
        Location::Dir(_) => {
            open_items(&b, m, one, all_dirs);
            b.section()
                .cmd("Cut", "cut")
                .cmd("Copy", "copy")
                .cmd_if(one && all_dirs, "Paste Into Folder", "paste-into")
                .cmd(if one { "Copy Path" } else { "Copy Paths" }, "copy-path")
                .cmd("Put on the Shelf", "shelve");
            b.section()
                .cmd(if one { "Rename…" } else { "Rename All…" }, "rename")
                .cmd("Duplicate", "duplicate")
                .cmd("Create Link", "link")
                .cmd_if(m.split, "Copy to Other Pane", "copy-to-other-pane")
                .cmd_if(m.split, "Move to Other Pane", "move-to-other-pane");
            let archives = m.selected.iter().all(|e| !e.is_dir && detect_archive_format(&e.path).is_some());
            b.section()
                .cmd_if(archives, "Extract Here", "extract")
                .cmd_if(archives, "Extract To…", "extract-to")
                .cmd("Create Archive…", "compress");
            let entries: Vec<FileEntry> = m.selected.iter().map(|e| (**e).clone()).collect();
            custom_actions(&b, &entries);
            if all_dirs {
                let s = b.section();
                s.cmd_if(one, "Add to Bookmarks", "bookmark-selected");
                s.menu.append_item(&color_item());
            }
            b.section().cmd("Move to Trash", "trash").cmd("Delete Permanently…", "delete");
            b.section().cmd("Properties", "properties");
        }
    }
    b.menu
}

fn background_menu(b: &Builder, m: &PaneMenu) {
    let s = b.section();
    s.cmd("New Folder…", "new-folder").cmd("New File…", "new-file");
    if !m.templates.is_empty() {
        let sub = Section { ctx: b.ctx, menu: gio::Menu::new() };
        for (name, path) in m.templates {
            sub.with(&plain(name), "new-from-template", &path.to_string_lossy());
        }
        s.menu.append_submenu(Some("New From Template"), &sub.menu);
    }
    b.section().cmd("Paste", "paste").cmd("Paste as Links", "paste-link");
    b.section().cmd("Select All", "select-all").cmd("Select by Pattern…", "select-pattern");
    let view = Section { ctx: b.ctx, menu: gio::Menu::new() };
    view.cmd("List", "view-list").cmd("Icons", "view-grid").cmd("Compact", "view-compact");
    let s = b.section();
    s.menu.append_submenu(Some("Sort By"), &sort_menu(b.ctx));
    s.menu.append_submenu(Some("View"), &view.menu);
    s.cmd("Show Hidden Files", "show-hidden");
    if let Some(here) = &m.here {
        custom_actions(b, std::slice::from_ref(here));
    }
    b.section().cmd("Bookmark This Folder", "bookmark").cmd("Properties", "properties");
}

fn open_items(b: &Builder, m: &PaneMenu, one: bool, all_dirs: bool) {
    let s = b.section();
    if all_dirs {
        s.cmd("Open", "open").cmd("Open in New Tab", "open-in-tab").cmd("Open in New Window", "open-in-window");
        s.cmd_if(m.searching && one, "Show in Its Folder", "show-in-folder");
        return;
    }
    let first = &m.selected[0];
    let same_type = m.selected.iter().all(|e| e.mime == first.mime && !e.is_dir);
    let apps = if same_type { desktop::list_desktop_apps_sync(Some(&first.mime)) } else { Vec::new() };
    let default = apps.iter().find(|a| a.is_default);
    let label = match default {
        Some(app) if first.kind != FileKind::BrokenSymlink => format!("Open With {}", plain(&app.name)),
        _ => "Open".into(),
    };
    let inside = one && detect_archive_format(&first.path).is_some();
    if inside {
        s.cmd("Open", "open");
    } else {
        s.cmd(&label, "open");
    }
    s.cmd_if(one && first.is_executable, "Run", "run");
    if same_type {
        let others: Vec<_> = apps.iter().filter(|a| a.recommended && (inside || !a.is_default)).take(12).collect();
        if others.is_empty() {
            s.cmd("Open With…", "open-with-other");
        } else {
            let sub = Section { ctx: b.ctx, menu: gio::Menu::new() };
            for a in others {
                sub.with(&plain(&a.name), "open-with", &a.desktop_id);
            }
            let more = gio::Menu::new();
            more.append(Some("Other Application…"), Some("win.open-with-other"));
            sub.menu.append_section(None, &more);
            s.menu.append_submenu(Some("Open With"), &sub.menu);
        }
    }
    s.cmd_if(m.searching && one, "Show in Its Folder", "show-in-folder");
}

fn custom_actions(b: &Builder, entries: &[FileEntry]) {
    let s = b.section();
    for a in b.ctx.actions.borrow().iter().filter(|a| a.matches_selection(entries)) {
        s.with(&plain(&a.name), "custom", &a.id);
    }
}

/// How files are shown, and which parts the window has.
pub fn view_menu(ctx: &AppContext) -> gio::Menu {
    let b = Builder { ctx, menu: gio::Menu::new() };
    b.section().cmd("List", "view-list").cmd("Icons", "view-grid").cmd("Compact", "view-compact");
    b.section().cmd("Larger", "zoom-in").cmd("Smaller", "zoom-out");
    b.section().menu.append_submenu(Some("Sort By"), &sort_menu(ctx));
    b.section()
        .cmd("Sidebar", "sidebar")
        .cmd("Two Panes", "split")
        .cmd("Preview", "preview")
        .cmd("Terminal", "terminal");
    b.section().cmd("Hidden Files", "show-hidden");
    b.section().cmd("Appearance…", "appearance");
    b.menu
}

fn sort_menu(ctx: &AppContext) -> gio::Menu {
    let sort = Section { ctx, menu: gio::Menu::new() };
    sort.with("Name", "sort-by", "name");
    for c in Column::ALL {
        sort.with(c.title(), "sort-by", c.id());
    }
    let order = gio::Menu::new();
    order.append(Some("Reverse Order"), Some("win.sort-descending"));
    sort.menu.append_section(None, &order);
    sort.menu
}

/// The menu for the program and the window.
pub fn main_menu(ctx: &AppContext) -> gio::Menu {
    let b = Builder { ctx, menu: gio::Menu::new() };
    b.section().cmd("New Window", "new-window").cmd("New Tab", "new-tab").cmd("Reopen Closed Tab", "reopen-tab");
    b.section().cmd("New Folder…", "new-folder").cmd("New File…", "new-file");
    b.section().cmd("Undo", "undo").cmd("Redo", "redo");
    b.section().cmd("Search in Subfolders", "search").cmd("Select by Pattern…", "select-pattern").cmd("Rename All…", "bulk-rename");
    b.section().cmd("Vim Keys", "vim-mode");
    b.section().cmd("Connect to Server…", "connect-server").cmd("Custom Actions…", "custom-actions");
    b.section().cmd("Keyboard Shortcuts", "shortcuts").cmd("About Thunder", "about");
    b.menu
}

/// The files in the user's Templates folder, which are offered when a new file is made.
pub fn templates() -> Vec<(String, PathBuf)> {
    let Some(dir) = dirs::template_dir().filter(|d| Some(d) != dirs::home_dir().as_ref()) else { return Vec::new() };
    let Ok(files) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut list: Vec<_> = files
        .flatten()
        .filter(|f| f.path().is_file() && f.path().to_str().is_some())
        .map(|f| (f.file_name().to_string_lossy().into_owned(), f.path()))
        .filter(|(name, _)| !name.starts_with('.'))
        .collect();
    list.sort_by(|a, b| crate::fs::natural_cmp(&a.0, &b.0));
    list.truncate(40);
    list
}
