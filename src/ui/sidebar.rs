// src/ui/sidebar.rs — Places, devices, servers and bookmarks, or a folder tree
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    gdk, gio, glib, Box as GtkBox, Button, DropTarget, GestureClick, Image, Label, Orientation, ProgressBar,
    ScrolledWindow, Stack, ToggleButton, Widget,
};

use crate::config::Bookmark;
use crate::fs::mounts::{MountInfo, MountKind};
use crate::fs::{format_bytes, DiskUsage};
use crate::ui::clipboard::copy_text;
use crate::ui::context::{special_folders, AppContext, AppEvent};
use crate::ui::dialogs;
use crate::ui::dnd::{drop_target, paths_of, Dest};
use crate::ui::location::Location;
use crate::ui::menu;
use crate::ui::tree::FolderTree;

#[derive(Debug, Clone)]
pub enum SidebarAction {
    Open(Location),
    OpenInTab(Location),
    OpenInWindow(Location),
    Properties(PathBuf),
}

/// Selects the single contextual tree root for `target`:
/// - Inside `home` -> shows ONLY the user's Home folder subtree.
/// - Outside `home` -> shows ONLY the Filesystem Root (`/`) subtree.
pub fn select_adaptive_tree_root(
    target: &Path,
    home: Option<&Path>,
) -> (String, &'static str, PathBuf) {
    if let Some(h) = home {
        if target.starts_with(h) {
            let hname = h
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Home".into());
            return (format!("{hname} (Home)"), "user-home-symbolic", h.to_path_buf());
        }
    }
    ("Filesystem (/)".into(), "drive-harddisk-symbolic", PathBuf::from("/"))
}

/// Pure helper selecting the deepest matching root and constructing the ancestor chain
/// `[root, ..., target]`. Exported for direct unit testing.
pub fn compute_tree_chain(roots: &[PathBuf], target: &Path) -> Option<(usize, Vec<PathBuf>)> {
    let (root_idx, root_path) = roots
        .iter()
        .enumerate()
        .filter(|(_, r)| target.starts_with(r))
        .max_by_key(|(_, r)| r.as_os_str().len())?;

    let mut chain = vec![root_path.clone()];
    if let Ok(rel) = target.strip_prefix(root_path) {
        let mut acc = root_path.clone();
        for comp in rel.components() {
            if let std::path::Component::Normal(seg) = comp {
                acc.push(seg);
                chain.push(acc.clone());
            }
        }
    }
    Some((root_idx, chain))
}

/// What a context menu was opened for.
#[derive(Clone)]
struct MenuTarget {
    location: Location,
    bookmark: Option<usize>,
}

pub struct Sidebar {
    pub widget: GtkBox,
    ctx: AppContext,
    on_action: Rc<dyn Fn(SidebarAction)>,
    stack: Stack,
    places: GtkBox,
    devices: GtkBox,
    network: GtkBox,
    bookmarks: GtkBox,
    disk_box: GtkBox,
    disk_bar: ProgressBar,
    disk_label: Label,
    rows: RefCell<Vec<(Location, glib::WeakRef<Button>)>>,
    active: RefCell<Location>,
    menu_for: RefCell<Option<MenuTarget>>,
    tree: Rc<FolderTree>,
}

impl Sidebar {
    pub fn new(ctx: &AppContext, mode: &str, show_hidden: bool, on_action: impl Fn(SidebarAction) + 'static) -> Rc<Self> {
        let on_action: Rc<dyn Fn(SidebarAction)> = Rc::new(on_action);
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("thunder-sidebar");
        root.set_width_request(170);

        let modes = GtkBox::new(Orientation::Horizontal, 0);
        modes.add_css_class("thunder-switch");
        let toggle = |label: &str| {
            let b = ToggleButton::with_label(label);
            b.set_hexpand(true);
            b.set_focus_on_click(false);
            modes.append(&b);
            b
        };
        let (places_toggle, tree_toggle) = (toggle("Places"), toggle("Tree"));
        tree_toggle.set_group(Some(&places_toggle));
        root.append(&modes);

        let column = || GtkBox::new(Orientation::Vertical, 0);
        let (places, devices, network, bookmarks) = (column(), column(), column(), column());
        let all = column();
        let bookmarks_section = column();
        bookmarks_section.append(&section_label("Bookmarks"));
        bookmarks_section.append(&bookmarks);
        all.append(&places);
        all.append(&bookmarks_section);
        all.append(&section_label("Devices"));
        all.append(&devices);
        all.append(&section_label("Network"));
        all.append(&network);
        let places_scroll =
            ScrolledWindow::builder().vexpand(true).hscrollbar_policy(gtk4::PolicyType::Never).child(&all).build();

        let disk_box = GtkBox::new(Orientation::Vertical, 4);
        disk_box.add_css_class("thunder-disk-box");
        let disk_label = Label::builder().xalign(0.0).build();
        let disk_bar = ProgressBar::new();
        disk_bar.add_css_class("thunder-bar");
        disk_box.append(&disk_label);
        disk_box.append(&disk_bar);

        let sidebar = Rc::new_cyclic(|weak: &std::rc::Weak<Self>| {
            let weak = weak.clone();
            let on_menu = Rc::new(move |w: &Widget, path: &Path, x: f64, y: f64| {
                if let Some(s) = weak.upgrade() {
                    s.show_menu(w, MenuTarget { location: Location::Dir(path.into()), bookmark: None }, x, y);
                }
            });
            let tree = FolderTree::new(ctx, show_hidden, on_action.clone(), on_menu);
            let stack = Stack::builder().vexpand(true).build();
            stack.add_named(&places_scroll, Some("places"));
            stack.add_named(&tree.widget, Some("tree"));
            Self {
                widget: root,
                ctx: ctx.clone(),
                on_action,
                stack,
                places,
                devices,
                network,
                bookmarks,
                disk_box,
                disk_bar,
                disk_label,
                rows: RefCell::default(),
                active: RefCell::new(Location::Dir("/".into())),
                menu_for: RefCell::default(),
                tree,
            }
        });
        sidebar.widget.append(&sidebar.stack);
        sidebar.widget.append(&sidebar.disk_box);
        sidebar.disk_box.set_visible(false);

        let start = if mode.eq_ignore_ascii_case("tree") { &tree_toggle } else { &places_toggle };
        start.set_active(true);
        sidebar.stack.set_visible_child_name(if mode.eq_ignore_ascii_case("tree") { "tree" } else { "places" });
        let weak = Rc::downgrade(&sidebar);
        tree_toggle.connect_toggled(move |b| {
            let Some(s) = weak.upgrade() else { return };
            s.stack.set_visible_child_name(if b.is_active() { "tree" } else { "places" });
            s.sync_tree();
        });
        bookmarks_section.add_controller(sidebar.bookmark_drop());
        sidebar.add_menu_actions();
        sidebar.fill_places();
        sidebar.fill_devices();
        sidebar.fill_bookmarks();
        sidebar
    }

    pub fn mode(&self) -> &'static str {
        if self.tree_shown() { "tree" } else { "places" }
    }

    fn tree_shown(&self) -> bool {
        self.stack.visible_child_name().is_some_and(|n| n == "tree")
    }

    pub fn set_show_hidden(&self, show: bool) {
        self.tree.set_show_hidden(show);
    }

    /// Marks the location shown in the window.
    pub fn set_active(&self, location: &Location) {
        self.active.replace(location.clone());
        self.mark_active();
        self.sync_tree();
    }

    fn sync_tree(&self) {
        if self.tree_shown() {
            let active = self.active.borrow().clone();
            let folder = (active != Location::Trash).then(|| active.nearest_folder());
            self.tree.set_active(folder.as_deref());
        }
    }

    fn mark_active(&self) {
        let active = self.active.borrow();
        self.rows.borrow_mut().retain(|(l, b)| {
            let Some(b) = b.upgrade().filter(|b| b.root().is_some() || b.parent().is_some()) else { return false };
            if *l == *active {
                b.add_css_class("thunder-sidebar-active");
            } else {
                b.remove_css_class("thunder-sidebar-active");
            }
            true
        });
    }

    pub fn update_disk_usage(&self, usage: Option<DiskUsage>) {
        self.disk_box.set_visible(usage.is_some());
        if let Some(du) = usage {
            let used = du.total_bytes.saturating_sub(du.free_bytes);
            let full = (used as f64 / du.total_bytes.max(1) as f64).clamp(0.0, 1.0);
            self.disk_bar.set_fraction(full);
            if full > 0.9 {
                self.disk_bar.add_css_class("thunder-full");
            } else {
                self.disk_bar.remove_css_class("thunder-full");
            }
            let text = format!("{} free of {}", format_bytes(du.available_bytes), format_bytes(du.total_bytes));
            self.disk_label.set_text(&text);
        }
    }

    pub fn app_event(self: &Rc<Self>, evt: &AppEvent) {
        match evt {
            AppEvent::Bookmarks => self.fill_bookmarks(),
            AppEvent::Devices => self.fill_devices(),
            AppEvent::FolderColors | AppEvent::Icons => {
                self.fill_places();
                self.fill_bookmarks();
            }
            _ => {}
        }
        self.tree.app_event(evt);
    }

    /// The items of a folder that is on screen have changed.
    pub fn dir_changed(&self, dir: &Path) {
        if self.tree_shown() {
            self.tree.dir_changed(dir);
        }
    }

    // -- Rows -----------------------------------------------------------------------------------

    /// A row that leads somewhere, with everything that can be done with it.
    fn row(self: &Rc<Self>, label: &str, icon: Image, location: Location, bookmark: Option<usize>) -> Button {
        let row = plain_row(label, &icon);
        let weak = Rc::downgrade(self);
        let to = location.clone();
        row.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade() {
                (s.on_action)(SidebarAction::Open(to.clone()));
            }
        });
        let click = GestureClick::builder().button(0).propagation_phase(gtk4::PropagationPhase::Capture).build();
        let weak = Rc::downgrade(self);
        let to = location.clone();
        click.connect_pressed(move |g, _, x, y| {
            let (Some(s), Some(w)) = (weak.upgrade(), g.widget()) else { return };
            let ctrl = g.current_event_state().contains(gdk::ModifierType::CONTROL_MASK);
            match g.current_button() {
                gdk::BUTTON_SECONDARY => s.show_menu(&w, MenuTarget { location: to.clone(), bookmark }, x, y),
                gdk::BUTTON_MIDDLE => (s.on_action)(SidebarAction::OpenInTab(to.clone())),
                gdk::BUTTON_PRIMARY if ctrl => (s.on_action)(SidebarAction::OpenInTab(to.clone())),
                _ => return,
            }
            g.set_state(gtk4::EventSequenceState::Claimed);
        });
        row.add_controller(click);
        let to = location.clone();
        row.add_controller(drop_target(&self.ctx, move |_, _, _| match &to {
            Location::Dir(p) => Some(Dest::Folder(p.clone())),
            Location::Trash => Some(Dest::Trash),
            _ => None,
        }));
        self.rows.borrow_mut().push((location, row.downgrade()));
        row
    }

    fn folder_image(&self, path: &Path) -> Image {
        let image = Image::builder().pixel_size(18).build();
        self.ctx.set_folder_icon(&image, path, 18);
        image
    }

    /// A standard folder. Icon themes have small pictures of their own for these.
    fn place_image(&self, path: &Path, icon: &str) -> Image {
        if self.ctx.own_icons() {
            return self.folder_image(path);
        }
        let image = Image::from_icon_name(&format!("{icon}-symbolic"));
        image.set_pixel_size(18);
        image
    }

    fn fill_places(self: &Rc<Self>) {
        clear(&self.places);
        if let Some(home) = dirs::home_dir() {
            self.places.append(&self.row("Home", self.place_image(&home, "user-home"), Location::Dir(home), None));
        }
        for (label, icon, path) in special_folders() {
            // These two are rarely wanted here; they can be bookmarked.
            if matches!(label, "Templates" | "Public") || !path.is_dir() {
                continue;
            }
            let image = self.place_image(&path, icon);
            self.places.append(&self.row(label, image, Location::Dir(path), None));
        }
        self.places.append(&self.row("Trash", Image::from_icon_name("user-trash-symbolic"), Location::Trash, None));
        self.mark_active();
    }

    fn fill_devices(self: &Rc<Self>) {
        clear(&self.devices);
        clear(&self.network);
        let disk = Image::from_icon_name("drive-harddisk-symbolic");
        self.devices.append(&self.row("File System", disk, Location::Dir("/".into()), None));
        for m in self.ctx.devices.mounts.borrow().iter().filter(|m| m.mount_point != Path::new("/")) {
            let list = if m.kind == MountKind::Network { &self.network } else { &self.devices };
            list.append(&self.mount_row(m));
        }
        for dev in self.ctx.devices.unmounted.borrow().iter() {
            let label = if dev.size.is_empty() { dev.label.clone() } else { format!("{} ({})", dev.label, dev.size) };
            let row = plain_row(&label, &Image::from_icon_name("drive-removable-media-symbolic"));
            row.add_css_class("dim-label");
            row.set_tooltip_text(Some("Click to mount and open it"));
            let (weak, dev) = (Rc::downgrade(self), dev.clone());
            row.connect_clicked(move |b| {
                b.set_sensitive(false);
                let Some(s) = weak.upgrade() else { return };
                let act = s.on_action.clone();
                s.ctx.mount_device(&dev, move |folder| act(SidebarAction::Open(Location::Dir(folder))));
            });
            self.devices.append(&row);
        }
        for volume in self.ctx.devices.volumes.borrow().iter() {
            let row = plain_row(&volume.name(), &Image::from_gicon(&volume.symbolic_icon()));
            row.add_css_class("dim-label");
            row.set_tooltip_text(Some("Click to connect and open it"));
            let (weak, volume) = (Rc::downgrade(self), volume.clone());
            row.connect_clicked(move |b| {
                b.set_sensitive(false);
                let Some(s) = weak.upgrade() else { return };
                let act = s.on_action.clone();
                s.ctx.mount_volume(&volume, move |folder| act(SidebarAction::Open(Location::Dir(folder))));
            });
            self.devices.append(&row);
        }
        let connect = plain_row("Connect to Server…", &Image::from_icon_name("list-add-symbolic"));
        connect.set_action_name(Some("win.connect-server"));
        self.network.append(&connect);
        self.mark_active();
    }

    fn mount_row(self: &Rc<Self>, m: &MountInfo) -> GtkBox {
        let icon = match m.kind {
            MountKind::Local => "drive-harddisk-symbolic",
            MountKind::Removable => "drive-removable-media-symbolic",
            MountKind::Network => "network-server-symbolic",
        };
        let row = GtkBox::new(Orientation::Horizontal, 2);
        let place = self.row(&m.label, Image::from_icon_name(icon), Location::Dir(m.mount_point.clone()), None);
        place.set_hexpand(true);
        place.set_tooltip_text(Some(&format!("{} ({})", m.mount_point.display(), m.fs_type)));
        row.append(&place);
        if m.is_ejectable {
            let eject = Button::builder().icon_name("media-eject-symbolic").has_frame(false).tooltip_text("Unmount").build();
            eject.add_css_class("thunder-eject");
            let (ctx, path) = (self.ctx.clone(), m.mount_point.clone());
            eject.connect_clicked(move |b| {
                b.set_sensitive(false);
                ctx.unmount(&path);
            });
            row.append(&eject);
        }
        row
    }

    fn fill_bookmarks(self: &Rc<Self>) {
        clear(&self.bookmarks);
        let list = self.ctx.bookmarks.borrow();
        for (i, b) in list.iter().enumerate() {
            let row = self.row(&b.name, self.folder_image(&b.path), Location::from_path(&b.path, self.ctx.home_trash()), Some(i));
            row.set_tooltip_text(Some(&b.path.to_string_lossy()));
            self.bookmarks.append(&row);
        }
        if list.is_empty() {
            let empty = Label::builder().label("Drop folders here").xalign(0.0).wrap(true).build();
            empty.add_css_class("thunder-sidebar-note");
            self.bookmarks.append(&empty);
        }
        drop(list);
        self.mark_active();
    }

    /// Folders dropped on the section, but not on one of its rows, become bookmarks.
    fn bookmark_drop(&self) -> DropTarget {
        let target = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY | gdk::DragAction::MOVE);
        let ctx = self.ctx.clone();
        target.connect_drop(move |_, value, _, _| {
            let Ok(files) = value.get::<gdk::FileList>() else { return false };
            let (ctx, paths) = (ctx.clone(), paths_of(&files));
            glib::spawn_future_local(async move {
                let dirs = ctx.blocking(move || paths.into_iter().filter(|p| p.is_dir()).collect::<Vec<_>>()).await;
                for d in dirs.unwrap_or_default() {
                    ctx.add_bookmark(&d);
                }
            });
            true
        });
        target
    }

    // -- Context menu ---------------------------------------------------------------------------

    fn show_menu(&self, at: &Widget, target: MenuTarget, x: f64, y: f64) {
        let menu = gio::Menu::new();
        let section = |items: &[(&str, &str)]| {
            let s = gio::Menu::new();
            items.iter().for_each(|(label, action)| s.append(Some(label), Some(action)));
            menu.append_section(None, &s);
            s
        };
        section(&[("Open in New Tab", "side.open-tab"), ("Open in New Window", "side.open-window")]);
        let folder = target.location.folder().map(Path::to_path_buf);
        if folder.is_some() {
            section(&[("Copy Path", "side.copy-path")]);
        } else {
            section(&[("Empty Trash…", "win.empty-trash")]);
        }
        if let Some(i) = target.bookmark {
            let s = section(&[("Rename Bookmark…", "side.rename")]);
            if i > 0 {
                s.append(Some("Move Up"), Some("side.up"));
            }
            if i + 1 < self.ctx.bookmarks.borrow().len() {
                s.append(Some("Move Down"), Some("side.down"));
            }
            s.append(Some("Remove Bookmark"), Some("side.remove"));
        } else if let Some(f) = &folder {
            if !self.ctx.bookmarks.borrow().iter().any(|b| b.path == *f) {
                section(&[("Add to Bookmarks", "side.add")]);
            }
        }
        let mounts = self.ctx.devices.mounts.borrow();
        if mounts.iter().any(|m| m.is_ejectable && Some(&m.mount_point) == folder.as_ref()) {
            section(&[("Unmount", "side.unmount")]);
        }
        if folder.is_some() {
            section(&[]).append_item(&menu::color_item());
            section(&[("Properties", "side.properties")]);
        }
        self.menu_for.replace(Some(target));
        let point = at.compute_point(&self.widget, &gtk4::graphene::Point::new(x as f32, y as f32));
        let (x, y) = point.map_or((x, y), |p| (p.x() as f64, p.y() as f64));
        let pop = menu::popup(&self.widget, &menu, x, y);
        if let Some(f) = folder {
            menu::add_color_row(&self.ctx, &pop, vec![f]);
        }
        pop.popup();
    }

    fn add_menu_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        let add = |name: &str, run: fn(&Rc<Sidebar>, MenuTarget)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(s) = weak.upgrade() {
                    let target = s.menu_for.borrow().clone();
                    if let Some(t) = target {
                        run(&s, t);
                    }
                }
            });
            group.add_action(&action);
        };
        add("open-tab", |s, t| (s.on_action)(SidebarAction::OpenInTab(t.location)));
        add("open-window", |s, t| (s.on_action)(SidebarAction::OpenInWindow(t.location)));
        add("copy-path", |_, t| copy_text(&t.location.display()));
        add("properties", |s, t| (s.on_action)(SidebarAction::Properties(t.location.nearest_folder())));
        add("unmount", |s, t| s.ctx.unmount(&t.location.nearest_folder()));
        add("add", |s, t| {
            s.ctx.add_bookmark(&t.location.nearest_folder());
        });
        add("remove", |s, t| s.edit_bookmark(t, |list, i| {
            list.remove(i);
        }));
        add("up", |s, t| s.edit_bookmark(t, |list, i| if i > 0 { list.swap(i, i - 1) }));
        add("down", |s, t| s.edit_bookmark(t, |list, i| if i + 1 < list.len() { list.swap(i, i + 1) }));
        add("rename", |s, t| {
            let s = s.clone();
            glib::spawn_future_local(async move {
                let Some(old) = t.bookmark.and_then(|i| s.ctx.bookmarks.borrow().get(i).cloned()) else { return };
                let window = s.widget.root().and_downcast::<gtk4::Window>();
                let prompt = dialogs::NamePrompt {
                    title: "Rename Bookmark",
                    initial: &old.name,
                    ok: "Rename",
                    whole: true,
                    taken: Box::new(|_| false),
                };
                if let Some(name) = dialogs::ask_name(window.as_ref(), prompt).await {
                    s.edit_bookmark(t, move |list, i| list[i].name = name);
                }
            });
        });
        self.widget.insert_action_group("side", Some(&group));
    }

    fn edit_bookmark(&self, t: MenuTarget, change: impl FnOnce(&mut Vec<Bookmark>, usize)) {
        self.ctx.edit_bookmarks(|list| {
            // The list may have changed in another window.
            if let Some(i) = t.bookmark.filter(|i| list.get(*i).is_some_and(|b| Some(b.path.as_path()) == t.location.folder())) {
                change(list, i);
            }
        });
    }
}

fn section_label(text: &str) -> Label {
    let l = Label::builder().label(text).xalign(0.0).build();
    l.add_css_class("thunder-section-label");
    l
}

fn plain_row(label: &str, icon: &Image) -> Button {
    let content = GtkBox::new(Orientation::Horizontal, 8);
    // All names begin at the same place.
    icon.set_width_request(18);
    content.append(icon);
    content.append(&Label::builder().label(label).xalign(0.0).ellipsize(gtk4::pango::EllipsizeMode::End).build());
    let b = Button::builder().child(&content).has_frame(false).focus_on_click(false).build();
    b.add_css_class("thunder-sidebar-row");
    b
}

fn clear(b: &GtkBox) {
    while let Some(child) = b.first_child() {
        b.remove(&child);
    }
}
