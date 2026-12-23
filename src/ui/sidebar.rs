// src/ui/sidebar.rs — Collapsible sidebar with Places, Devices/Mounts, Network, Bookmarks,
// Disk Usage meter, and a race-free adaptive multi-root async Directory Tree.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, GestureClick, Image, Label, Orientation, Popover, ProgressBar,
    ScrolledWindow, Stack, ToggleButton,
};

use crate::config::folder_colors::{FolderColorStore, FOLDER_SWATCHES};
use crate::config::{save_bookmarks, Bookmark, XdgPaths};
use crate::fs::mounts::{unmount_path, MountInfo, MountKind};
use crate::fs::scanner::{scan_directory_batched, ScanEvent};
use crate::fs::{format_bytes, DiskUsage};
use crate::runtime::RuntimeHub;
use crate::ui::{make_swatch_button, FolderIconCache};

/// Unique key isolating nodes per root subtree so expanding/collapsing `/`
/// never collides with or removes nodes belonging to `Home` or mount roots.
pub type TreeKey = (usize, PathBuf);

#[derive(Debug, Clone)]
pub enum SidebarAction {
    Navigate(PathBuf),
    OpenInNewTab(PathBuf),
    CopyPath(PathBuf),
    ConnectServer,
    FolderColorsChanged,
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

#[derive(Clone)]
struct TreeNodeHandle {
    row: GtkBox,
    nav_btn: Button,
    icon: Image,
    chevron: Button,
    children_box: GtkBox,
    depth: i32,
    is_root: bool,
    base_icon: String,
    loaded: Rc<Cell<bool>>,
    loading: Rc<Cell<bool>>,
}

#[derive(Clone)]
pub struct Sidebar {
    pub widget: GtkBox,
    stack: Stack,
    devices_box: GtkBox,
    network_box: GtkBox,
    bookmarks_box: GtkBox,
    tree_scroll: ScrolledWindow,
    tree_box: GtkBox,
    disk_bar: ProgressBar,
    disk_lbl: Label,
    bookmarks: Rc<RefCell<Vec<Bookmark>>>,
    place_buttons: Rc<RefCell<Vec<(PathBuf, Button)>>>,
    tree_nodes: Rc<RefCell<HashMap<TreeKey, TreeNodeHandle>>>,
    tree_roots: Rc<RefCell<Vec<(String, String, PathBuf)>>>,
    active_tree_root: Rc<RefCell<Option<PathBuf>>>,
    expanded_tree: Rc<RefCell<HashSet<TreeKey>>>,
    current_active: Rc<RefCell<Option<PathBuf>>>,
    tree_initialized: Rc<Cell<bool>>,
    show_hidden: Rc<Cell<bool>>,
    sync_gen: Rc<Cell<u64>>,
    on_action: Rc<dyn Fn(SidebarAction)>,
    runtime: RuntimeHub,
    xdg: XdgPaths,
    folder_colors: FolderColorStore,
    default_folder_color: Rc<RefCell<String>>,
    icon_cache: FolderIconCache,
    ctx_popover: Popover,
}

impl Sidebar {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bookmarks: Vec<Bookmark>,
        initial_mode: &str,
        initial_show_hidden: bool,
        xdg: XdgPaths,
        runtime: RuntimeHub,
        folder_colors: FolderColorStore,
        default_folder_color: Rc<RefCell<String>>,
        icon_cache: FolderIconCache,
        on_action: impl Fn(SidebarAction) + 'static,
    ) -> Self {
        let on_action: Rc<dyn Fn(SidebarAction)> = Rc::new(on_action);
        let root = GtkBox::new(Orientation::Vertical, 4);
        root.add_css_class("thunder-sidebar");
        root.set_hexpand(false);
        root.set_width_request(220);

        let mode_bar = GtkBox::new(Orientation::Horizontal, 0);
        mode_bar.add_css_class("linked");
        mode_bar.set_margin_bottom(4);
        let places_toggle = ToggleButton::with_label("Places");
        let tree_toggle = ToggleButton::with_label("Tree");
        tree_toggle.set_group(Some(&places_toggle));
        places_toggle.set_hexpand(true);
        tree_toggle.set_hexpand(true);
        places_toggle.set_focus_on_click(false);
        tree_toggle.set_focus_on_click(false);
        let start_tree = initial_mode.eq_ignore_ascii_case("tree");
        places_toggle.set_active(!start_tree);
        tree_toggle.set_active(start_tree);
        mode_bar.append(&places_toggle);
        mode_bar.append(&tree_toggle);
        root.append(&mode_bar);

        let stack = Stack::new();
        stack.set_vexpand(true);

        // Places view
        let places_scroll = ScrolledWindow::new();
        places_scroll.set_vexpand(true);
        places_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        let places_inner = GtkBox::new(Orientation::Vertical, 2);

        places_inner.append(&section_label("PLACES"));

        let mut static_places: Vec<(&str, &str, PathBuf)> = Vec::new();
        if let Some(h) = dirs::home_dir() {
            static_places.push(("Home", "user-home-symbolic", h));
        }
        if let Some(d) = dirs::desktop_dir() {
            static_places.push(("Desktop", "user-desktop-symbolic", d));
        }
        if let Some(d) = dirs::document_dir() {
            static_places.push(("Documents", "folder-documents-symbolic", d));
        }
        if let Some(d) = dirs::download_dir() {
            static_places.push(("Downloads", "folder-download-symbolic", d));
        }
        if let Some(d) = dirs::picture_dir() {
            static_places.push(("Pictures", "folder-pictures-symbolic", d));
        }
        static_places.push(("Trash", "user-trash-symbolic", xdg.trash_dir.join("files")));
        static_places.push(("Root", "drive-harddisk-symbolic", PathBuf::from("/")));

        let place_buttons: Rc<RefCell<Vec<(PathBuf, Button)>>> = Rc::new(RefCell::new(Vec::new()));
        for (label, icon, path) in static_places {
            let row = nav_row(label, icon, path.clone(), &on_action);
            place_buttons.borrow_mut().push((path, row.clone()));
            places_inner.append(&row);
        }

        places_inner.append(&section_label("DEVICES & MOUNTS"));
        let devices_box = GtkBox::new(Orientation::Vertical, 2);
        places_inner.append(&devices_box);

        places_inner.append(&section_label("NETWORK"));
        let network_box = GtkBox::new(Orientation::Vertical, 2);
        places_inner.append(&network_box);

        places_inner.append(&section_label("BOOKMARKS"));
        let bookmarks_box = GtkBox::new(Orientation::Vertical, 2);
        places_inner.append(&bookmarks_box);

        places_scroll.set_child(Some(&places_inner));

        // Adaptive multi-root Tree view
        let tree_scroll = ScrolledWindow::new();
        tree_scroll.set_vexpand(true);
        tree_scroll.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        let tree_box = GtkBox::new(Orientation::Vertical, 2);
        tree_scroll.set_child(Some(&tree_box));

        stack.add_named(&places_scroll, Some("places"));
        stack.add_named(&tree_scroll, Some("tree"));
        stack.set_visible_child_name(if start_tree { "tree" } else { "places" });
        root.append(&stack);

        // Disk Usage meter pinned to sidebar footer
        let disk_box = GtkBox::new(Orientation::Vertical, 4);
        disk_box.add_css_class("thunder-disk-box");
        let disk_lbl = Label::new(Some("Disk: —"));
        disk_lbl.set_xalign(0.0);
        disk_lbl.add_css_class("dim-label");
        let disk_bar = ProgressBar::new();
        disk_bar.add_css_class("thunder-disk-bar");
        disk_bar.set_fraction(0.0);
        disk_box.append(&disk_lbl);
        disk_box.append(&disk_bar);
        root.append(&disk_box);

        let ctx_popover = Popover::new();
        ctx_popover.set_parent(&root);
        ctx_popover.set_has_arrow(false);

        let initial_roots = Vec::new();

        let sidebar = Self {
            widget: root,
            stack,
            devices_box,
            network_box,
            bookmarks_box,
            tree_scroll,
            tree_box,
            disk_bar,
            disk_lbl,
            bookmarks: Rc::new(RefCell::new(bookmarks)),
            place_buttons,
            tree_nodes: Rc::new(RefCell::new(HashMap::new())),
            tree_roots: Rc::new(RefCell::new(initial_roots)),
            active_tree_root: Rc::new(RefCell::new(None)),
            expanded_tree: Rc::new(RefCell::new(HashSet::new())),
            current_active: Rc::new(RefCell::new(None)),
            tree_initialized: Rc::new(Cell::new(false)),
            show_hidden: Rc::new(Cell::new(initial_show_hidden)),
            sync_gen: Rc::new(Cell::new(0)),
            on_action,
            runtime,
            xdg,
            folder_colors,
            default_folder_color,
            icon_cache,
            ctx_popover,
        };

        sidebar.rebuild_bookmarks();
        sidebar.refresh_mounts();

        if start_tree {
            sidebar.tree_initialized.set(true);
            let target = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
            sidebar.adapt_tree_to(&target);
        }

        {
            let st = sidebar.stack.clone();
            places_toggle.connect_toggled(move |b| {
                if b.is_active() {
                    st.set_visible_child_name("places");
                }
            });
        }
        {
            let sb = sidebar.clone();
            tree_toggle.connect_toggled(move |b| {
                if b.is_active() {
                    sb.stack.set_visible_child_name("tree");
                    sb.tree_initialized.set(true);
                    let target = sb
                        .current_active
                        .borrow()
                        .clone()
                        .or_else(dirs::home_dir)
                        .unwrap_or_else(|| PathBuf::from("/"));
                    sb.adapt_tree_to(&target);
                }
            });
        }

        sidebar
    }

    pub fn mode(&self) -> String {
        self.stack
            .visible_child_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "places".into())
    }

    /// Re-applies colored folder icons to all visible tree nodes in place without collapsing.
    pub fn refresh_folder_icons(&self) {
        let def_col = self.default_folder_color.borrow().clone();
        for ((_, path), handle) in self.tree_nodes.borrow().iter() {
            if handle.is_root {
                continue;
            }
            if let Some(sw) = self.folder_colors.effective_swatch(path, &def_col) {
                let tex = self.icon_cache.get_or_render(sw, 24);
                handle.icon.set_paintable(Some(&tex));
            } else {
                handle.icon.set_icon_name(Some(&handle.base_icon));
            }
        }
        self.rebuild_bookmarks();
    }

    pub fn set_show_hidden(&self, show: bool) {
        if self.show_hidden.get() == show {
            return;
        }
        self.show_hidden.set(show);
        if self.tree_initialized.get() {
            let prev_expanded = self.expanded_tree.borrow().clone();
            self.rebuild_tree_roots();
            if let Some(active) = self.current_active.borrow().clone() {
                self.adapt_tree_to(&active);
            } else if let Some((rid, path)) = prev_expanded.into_iter().next() {
                let _ = rid;
                self.adapt_tree_to(&path);
            }
        }
    }

    pub fn update_disk_usage(&self, usage: Option<DiskUsage>) {
        if let Some(du) = usage {
            let used = du.total_bytes.saturating_sub(du.available_bytes);
            let frac = if du.total_bytes > 0 {
                (used as f64 / du.total_bytes as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            self.disk_bar.set_fraction(frac);
            self.disk_lbl.set_text(&format!(
                "{} free of {}",
                format_bytes(du.available_bytes),
                format_bytes(du.total_bytes)
            ));
        } else {
            self.disk_bar.set_fraction(0.0);
            self.disk_lbl.set_text("Disk: —");
        }
    }

    /// Highlights the active directory in Places and adaptively expands, highlights,
    /// and scrolls to it in the Tree view.
    pub fn sync_active_path(&self, target: &Path) {
        *self.current_active.borrow_mut() = Some(target.to_path_buf());

        for (p, btn) in self.place_buttons.borrow().iter() {
            if p == target {
                btn.add_css_class("thunder-sidebar-active");
            } else {
                btn.remove_css_class("thunder-sidebar-active");
            }
        }

        if self.tree_initialized.get() {
            self.adapt_tree_to(target);
        }
    }

    pub fn add_bookmark(&self, path: &Path) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        {
            let mut list = self.bookmarks.borrow_mut();
            if list.iter().any(|b| b.path == path) {
                return;
            }
            list.push(Bookmark {
                name,
                path: path.to_path_buf(),
            });
            let _ = save_bookmarks(&self.xdg, &list);
        }
        self.rebuild_bookmarks();
    }

    pub fn rebuild_bookmarks(&self) {
        clear_box(&self.bookmarks_box);
        let list = self.bookmarks.borrow().clone();
        if list.is_empty() {
            let empty = Label::new(Some("No bookmarks yet"));
            empty.set_xalign(0.0);
            empty.set_margin_start(8);
            empty.set_opacity(0.5);
            self.bookmarks_box.append(&empty);
            return;
        }
        for bm in list {
            let row = GtkBox::new(Orientation::Horizontal, 4);
            let nav = nav_row(&bm.name, "user-bookmarks-symbolic", bm.path.clone(), &self.on_action);
            nav.set_hexpand(true);
            let rm = Button::from_icon_name("window-close-symbolic");
            rm.set_has_frame(false);
            rm.set_tooltip_text(Some("Remove bookmark"));
            let sb = self.clone();
            let path_rm = bm.path.clone();
            rm.connect_clicked(move |_| {
                {
                    let mut list = sb.bookmarks.borrow_mut();
                    list.retain(|b| b.path != path_rm);
                    let _ = save_bookmarks(&sb.xdg, &list);
                }
                sb.rebuild_bookmarks();
            });
            row.append(&nav);
            row.append(&rm);
            self.bookmarks_box.append(&row);
        }
    }

    pub fn refresh_mounts(&self) {
        let (tx, rx) = async_channel::bounded(1);
        self.runtime.mounts.refresh_detached(tx);
        let (rtx, rrx) = async_channel::bounded(1);
        self.runtime.spawn(async move {
            let _ = rtx
                .send(crate::fs::mounts::list_unmounted_removable().await)
                .await;
        });
        let sb = self.clone();
        glib::spawn_future_local(async move {
            let mounts = rx.recv().await.unwrap_or_default();
            let unmounted = rrx.recv().await.unwrap_or_default();
            sb.populate_mounts(mounts, unmounted);
        });
    }

    fn populate_mounts(
        &self,
        mounts: Vec<MountInfo>,
        unmounted: Vec<crate::fs::mounts::RemovableDevice>,
    ) {
        clear_box(&self.devices_box);
        clear_box(&self.network_box);

        let mut extra_tree_roots: Vec<(String, String, PathBuf)> = Vec::new();
        let mut net_count = 0usize;

        for m in mounts {
            let icon = match m.kind {
                MountKind::Local => "drive-harddisk-symbolic",
                MountKind::Removable => "drive-removable-media-symbolic",
                MountKind::Network => "network-server-symbolic",
            };
            if m.kind != MountKind::Local {
                extra_tree_roots.push((m.label.clone(), icon.into(), m.mount_point.clone()));
            }

            let row = GtkBox::new(Orientation::Horizontal, 4);
            let btn = nav_row(&m.label, icon, m.mount_point.clone(), &self.on_action);
            btn.set_hexpand(true);
            btn.set_tooltip_text(Some(&format!("{} ({})", m.mount_point.display(), m.fs_type)));
            row.append(&btn);

            if m.is_ejectable {
                let eject = Button::from_icon_name("media-eject-symbolic");
                eject.set_has_frame(false);
                eject.set_tooltip_text(Some("Unmount"));
                let mp = m.mount_point.clone();
                let sb = self.clone();
                eject.connect_clicked(move |_| {
                    let mp_bg = mp.clone();
                    let sb_ui = sb.clone();
                    let (tx, rx) = async_channel::bounded(1);
                    sb.runtime.spawn(async move {
                        let res = unmount_path(mp_bg).await;
                        let _ = tx.send(res).await;
                    });
                    glib::spawn_future_local(async move {
                        let _ = rx.recv().await;
                        sb_ui.refresh_mounts();
                    });
                });
                row.append(&eject);
            }

            if m.kind == MountKind::Network {
                self.network_box.append(&row);
                net_count += 1;
            } else {
                self.devices_box.append(&row);
            }
        }

        if net_count == 0 {
            let empty = Label::new(Some("No active network mounts"));
            empty.set_xalign(0.0);
            empty.set_margin_start(8);
            empty.set_opacity(0.5);
            self.network_box.append(&empty);
        }

        // One-click Connect to Server (GVfs: sftp://, smb://, nfs://, ftp://, mtp://)
        let conn_btn = Button::new();
        conn_btn.set_has_frame(false);
        conn_btn.set_focus_on_click(false);
        conn_btn.set_cursor_from_name(Some("pointer"));
        conn_btn.add_css_class("thunder-sidebar-row");
        let crow = GtkBox::new(Orientation::Horizontal, 8);
        crow.set_halign(Align::Start);
        crow.append(&Image::from_icon_name("list-add-symbolic"));
        crow.append(&Label::new(Some("Connect to Server…")));
        conn_btn.set_child(Some(&crow));
        {
            let act = self.on_action.clone();
            conn_btn.connect_clicked(move |_| act(SidebarAction::ConnectServer));
        }
        self.network_box.append(&conn_btn);

        // Unmounted removable USB drives with one-click udisksctl mount
        for dev in unmounted {
            let row = GtkBox::new(Orientation::Horizontal, 4);
            let btn = Button::new();
            btn.set_has_frame(false);
            btn.set_focus_on_click(false);
            btn.set_cursor_from_name(Some("pointer"));
            btn.set_hexpand(true);
            btn.add_css_class("thunder-sidebar-row");
            let b_inner = GtkBox::new(Orientation::Horizontal, 8);
            b_inner.set_halign(Align::Start);
            b_inner.append(&Image::from_icon_name("drive-removable-media-symbolic"));
            let label_txt = if dev.size.is_empty() {
                dev.label.clone()
            } else {
                format!("{} ({})", dev.label, dev.size)
            };
            let lbl = Label::new(Some(&label_txt));
            lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            b_inner.append(&lbl);
            btn.set_child(Some(&b_inner));
            btn.set_tooltip_text(Some(&format!("Click to mount {}", dev.dev_path)));

            let sb = self.clone();
            let dev_path = dev.dev_path.clone();
            btn.connect_clicked(move |_| {
                let dp = dev_path.clone();
                let (tx, rx) = async_channel::bounded(1);
                sb.runtime.spawn(async move {
                    let _ = tx
                        .send(crate::fs::mounts::udisks_mount_device(&dp).await)
                        .await;
                });
                let sb_ui = sb.clone();
                glib::spawn_future_local(async move {
                    if let Ok(Ok(Some(mp))) = rx.recv().await {
                        (sb_ui.on_action)(SidebarAction::Navigate(mp));
                    }
                    sb_ui.refresh_mounts();
                });
            });
            row.append(&btn);
            self.devices_box.append(&row);
        }
        let _ = extra_tree_roots;
    }

    /// Rebuilds the tree with the single contextual root for the current active path.
    pub fn rebuild_tree_roots(&self) {
        self.tree_initialized.set(true);
        self.sync_gen.set(self.sync_gen.get().wrapping_add(1));
        clear_box(&self.tree_box);
        self.tree_nodes.borrow_mut().clear();
        self.expanded_tree.borrow_mut().clear();
        *self.active_tree_root.borrow_mut() = None;

        let target = self
            .current_active
            .borrow()
            .clone()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        let home = dirs::home_dir();
        let (label, icon, root_path) = select_adaptive_tree_root(&target, home.as_deref());
        *self.tree_roots.borrow_mut() = vec![(label.clone(), icon.into(), root_path.clone())];
        *self.active_tree_root.borrow_mut() = Some(root_path.clone());
        self.append_tree_node(0, &self.tree_box, root_path, &label, icon, 0, true);
    }

    /// Ensures the tree shows ONLY the contextual root (`Home` if inside home,
    /// `/` if outside), expands every ancestor down to and including `target`,
    /// preserves hidden ancestor segments, highlights the active row, and scrolls into view.
    fn adapt_tree_to(&self, target: &Path) {
        let home = dirs::home_dir();
        let (root_label, root_icon, desired_root) = select_adaptive_tree_root(target, home.as_deref());

        let root_changed = self.active_tree_root.borrow().as_ref() != Some(&desired_root);
        if root_changed {
            self.sync_gen.set(self.sync_gen.get().wrapping_add(1));
            clear_box(&self.tree_box);
            self.tree_nodes.borrow_mut().clear();
            self.expanded_tree.borrow_mut().clear();
            *self.tree_roots.borrow_mut() =
                vec![(root_label.clone(), root_icon.into(), desired_root.clone())];
            *self.active_tree_root.borrow_mut() = Some(desired_root.clone());
            self.append_tree_node(0, &self.tree_box, desired_root.clone(), &root_label, root_icon, 0, true);
        }

        let my_gen = self.sync_gen.get().wrapping_add(1);
        self.sync_gen.set(my_gen);

        let root_paths = vec![desired_root];
        let Some((root_id, chain)) = compute_tree_chain(&root_paths, target) else {
            return;
        };

        // Clear existing highlight before adapting
        for node in self.tree_nodes.borrow().values() {
            node.nav_btn.remove_css_class("thunder-sidebar-active");
        }

        let sb = self.clone();
        let target_key = (root_id, target.to_path_buf());
        glib::spawn_future_local(async move {
            for (idx, ancestor) in chain.iter().enumerate() {
                if sb.sync_gen.get() != my_gen {
                    return; // Superseded by a newer navigation
                }
                let key = (root_id, ancestor.clone());
                let Some(handle) = sb.tree_nodes.borrow().get(&key).cloned() else {
                    break;
                };

                let required_child = chain.get(idx + 1).cloned();
                let is_last = required_child.is_none();

                // Always expand ancestors; also ensure the active folder itself shows children.
                let needs_load = !handle.loaded.get()
                    || required_child
                        .as_ref()
                        .map(|rc| !sb.tree_nodes.borrow().contains_key(&(root_id, rc.clone())))
                        .unwrap_or(false);

                if needs_load {
                    sb.load_and_expand_node(key.clone(), handle.clone(), required_child)
                        .await;
                } else if !sb.expanded_tree.borrow().contains(&key) {
                    sb.expanded_tree.borrow_mut().insert(key.clone());
                    handle.chevron.set_icon_name("pan-down-symbolic");
                    handle.children_box.set_visible(true);
                }

                if sb.sync_gen.get() != my_gen {
                    return;
                }
                if is_last {
                    handle.nav_btn.add_css_class("thunder-sidebar-active");
                    sb.scroll_row_into_view(&handle.row);
                    break;
                }
            }

            if sb.sync_gen.get() == my_gen {
                if let Some(h) = sb.tree_nodes.borrow().get(&target_key).cloned() {
                    h.nav_btn.add_css_class("thunder-sidebar-active");
                    sb.scroll_row_into_view(&h.row);
                }
            }
        });
    }

    fn scroll_row_into_view(&self, row: &GtkBox) {
        let row_c = row.clone();
        let tree_box = self.tree_box.clone();
        let vadj = self.tree_scroll.vadjustment();
        glib::idle_add_local_once(move || {
            if let Some(bounds) = row_c.compute_bounds(&tree_box) {
                let top = bounds.y() as f64;
                let bottom = top + bounds.height() as f64;
                let view_top = vadj.value();
                let page = vadj.page_size();
                if page <= 0.0 {
                    return;
                }
                if top < view_top {
                    vadj.set_value(top.max(0.0));
                } else if bottom > view_top + page {
                    vadj.set_value((bottom - page + 12.0).max(0.0));
                }
            }
        });
    }

    async fn load_and_expand_node(
        &self,
        key: TreeKey,
        handle: TreeNodeHandle,
        required_child: Option<PathBuf>,
    ) {
        // Prevent duplicate concurrent scans for the same node
        if handle.loading.get() {
            return;
        }
        handle.loading.set(true);

        let (root_id, node_path) = key.clone();
        self.expanded_tree.borrow_mut().insert(key.clone());
        handle.chevron.set_icon_name("pan-down-symbolic");
        handle.children_box.set_visible(true);

        let (tx, rx) = async_channel::unbounded();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timeout = self
            .runtime
            .mounts
            .is_remote_path(&node_path)
            .then_some(self.runtime.remote_timeout);
        let scan_hidden = self.show_hidden.get();
        let scan_path = node_path.clone();

        self.runtime.spawn(async move {
            scan_directory_batched(scan_path, scan_hidden, timeout, cancel, tx).await;
        });

        let mut dirs = Vec::new();
        while let Ok(evt) = rx.recv().await {
            match evt {
                ScanEvent::Batch(batch) => {
                    for e in batch {
                        if e.is_dir {
                            dirs.push(e.path);
                        }
                    }
                }
                ScanEvent::Done { .. } | ScanEvent::Error(_) => break,
            }
        }

        // Ensure hidden ancestor on the active navigation chain appears even if hidden files are off
        if let Some(req) = required_child {
            if !dirs.iter().any(|p| p == &req) {
                dirs.push(req);
            }
        }

        dirs.sort_by_key(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        });
        dirs.truncate(250);

        // Clear old descendant entries scoped strictly to this `root_id`
        {
            let mut map = self.tree_nodes.borrow_mut();
            map.retain(|(rid, p), _| {
                *rid != root_id || p == &node_path || !p.starts_with(&node_path)
            });
        }
        clear_box(&handle.children_box);

        for d in dirs {
            let name = d
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/".into());
            self.append_tree_node(
                root_id,
                &handle.children_box,
                d,
                &name,
                "folder-symbolic",
                handle.depth + 1,
                false,
            );
        }

        handle.loaded.set(true);
        handle.loading.set(false);
    }

    fn collapse_node(&self, key: &TreeKey, handle: &TreeNodeHandle) {
        let (root_id, node_path) = key;
        self.expanded_tree
            .borrow_mut()
            .retain(|(rid, p)| *rid != *root_id || !p.starts_with(node_path));
        handle.chevron.set_icon_name("pan-end-symbolic");
        handle.loaded.set(false);
        handle.loading.set(false);

        let mut map = self.tree_nodes.borrow_mut();
        map.retain(|(rid, p), _| {
            *rid != *root_id || p == node_path || !p.starts_with(node_path)
        });
        drop(map);

        clear_box(&handle.children_box);
    }

    #[allow(clippy::too_many_arguments)]
    fn append_tree_node(
        &self,
        root_id: usize,
        container: &GtkBox,
        path: PathBuf,
        label_text: &str,
        icon_name: &str,
        depth: i32,
        is_root: bool,
    ) {
        let key: TreeKey = (root_id, path.clone());
        let node_box = GtkBox::new(Orientation::Vertical, 1);
        let row = GtkBox::new(Orientation::Horizontal, 2);
        row.set_margin_start(depth * 14);

        let chevron = Button::from_icon_name("pan-end-symbolic");
        chevron.set_has_frame(false);
        chevron.set_focus_on_click(false);
        chevron.set_cursor_from_name(Some("pointer"));
        chevron.add_css_class("thunder-tree-chevron");

        let nav_btn = Button::new();
        nav_btn.set_has_frame(false);
        nav_btn.set_focus_on_click(false);
        nav_btn.set_cursor_from_name(Some("pointer"));
        nav_btn.set_hexpand(true);
        nav_btn.add_css_class("thunder-sidebar-row");
        if is_root {
            nav_btn.add_css_class("thunder-tree-root");
        }
        if self.current_active.borrow().as_deref() == Some(path.as_path()) {
            nav_btn.add_css_class("thunder-sidebar-active");
        }

        let content = GtkBox::new(Orientation::Horizontal, 7);
        content.set_halign(Align::Start);
        let icon = Image::new();
        icon.set_pixel_size(18);
        let def_col = self.default_folder_color.borrow().clone();
        if !is_root {
            if let Some(sw) = self.folder_colors.effective_swatch(&path, &def_col) {
                let tex = self.icon_cache.get_or_render(sw, 24);
                icon.set_paintable(Some(&tex));
            } else {
                icon.set_icon_name(Some(icon_name));
            }
        } else {
            icon.set_icon_name(Some(icon_name));
        }
        let lbl = Label::new(Some(label_text));
        lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        lbl.set_xalign(0.0);
        content.append(&icon);
        content.append(&lbl);
        nav_btn.set_child(Some(&content));

        row.append(&chevron);
        row.append(&nav_btn);
        node_box.append(&row);

        let children_box = GtkBox::new(Orientation::Vertical, 1);
        node_box.append(&children_box);
        container.append(&node_box);

        let handle = TreeNodeHandle {
            row,
            nav_btn: nav_btn.clone(),
            icon,
            chevron: chevron.clone(),
            children_box,
            depth,
            is_root,
            base_icon: icon_name.to_string(),
            loaded: Rc::new(Cell::new(false)),
            loading: Rc::new(Cell::new(false)),
        };
        self.tree_nodes.borrow_mut().insert(key.clone(), handle.clone());

        // Clicking the folder row navigates; `sync_active_path -> adapt_tree_to` handles expansion cleanly
        {
            let sb = self.clone();
            let target = path.clone();
            nav_btn.connect_clicked(move |_| {
                (sb.on_action)(SidebarAction::Navigate(target.clone()));
            });
        }

        // Right-click context menu on tree rows
        let rclick = GestureClick::new();
        rclick.set_button(3);
        {
            let sb = self.clone();
            let p_rc = path.clone();
            let btn_rc = nav_btn.clone();
            rclick.connect_pressed(move |_, _, x, y| {
                sb.show_tree_context_menu(&btn_rc, &p_rc, x as i32, y as i32);
            });
        }
        nav_btn.add_controller(rclick);

        // Clicking the chevron toggles expand/collapse strictly inside this root_id
        {
            let sb = self.clone();
            let k = key;
            let h = handle;
            chevron.connect_clicked(move |_| {
                if sb.expanded_tree.borrow().contains(&k) {
                    sb.collapse_node(&k, &h);
                } else {
                    let sb_async = sb.clone();
                    let k_c = k.clone();
                    let h_c = h.clone();
                    glib::spawn_future_local(async move {
                        sb_async.load_and_expand_node(k_c, h_c, None).await;
                    });
                }
            });
        }
    }

    fn show_tree_context_menu(&self, anchor: &impl IsA<gtk4::Widget>, path: &Path, x: i32, y: i32) {
        let menu = GtkBox::new(Orientation::Vertical, 2);
        menu.set_margin_start(4);
        menu.set_margin_end(4);
        menu.set_margin_top(4);
        menu.set_margin_bottom(4);

        let pop = self.ctx_popover.clone();
        let add = |label: &str, cb: Box<dyn Fn()>| {
            let b = Button::with_label(label);
            b.set_has_frame(false);
            if let Some(l) = b.child().and_downcast::<Label>() {
                l.set_xalign(0.0);
            }
            let pop_c = pop.clone();
            b.connect_clicked(move |_| {
                pop_c.popdown();
                cb();
            });
            menu.append(&b);
        };

        let p1 = path.to_path_buf();
        let act1 = self.on_action.clone();
        add("Open", Box::new(move || act1(SidebarAction::Navigate(p1.clone()))));

        let p2 = path.to_path_buf();
        let act2 = self.on_action.clone();
        add(
            "Open in New Tab",
            Box::new(move || act2(SidebarAction::OpenInNewTab(p2.clone()))),
        );

        let p3 = path.to_path_buf();
        let sb_bm = self.clone();
        add(
            "Bookmark Folder",
            Box::new(move || sb_bm.add_bookmark(&p3)),
        );

        let p4 = path.to_path_buf();
        let act4 = self.on_action.clone();
        add(
            "Copy Path",
            Box::new(move || act4(SidebarAction::CopyPath(p4.clone()))),
        );

        // Folder Color swatch strip
        menu.append(&gtk4::Separator::new(Orientation::Horizontal));
        let col_lbl = Label::new(Some("FOLDER COLOR"));
        col_lbl.set_xalign(0.0);
        col_lbl.add_css_class("thunder-popover-section");
        col_lbl.set_margin_start(6);
        menu.append(&col_lbl);

        let swatch_row = GtkBox::new(Orientation::Horizontal, 5);
        swatch_row.set_margin_start(6);
        swatch_row.set_margin_end(6);
        swatch_row.set_margin_bottom(4);
        let current_tag = self.folder_colors.get(path);
        for sw in FOLDER_SWATCHES {
            let is_active = current_tag.as_deref() == Some(sw.id);
            let b = make_swatch_button(sw.id, sw.label, sw.tab_rgb, is_active, &self.icon_cache);
            let fc = self.folder_colors.clone();
            let rt = self.runtime.clone();
            let target = path.to_path_buf();
            let pop_c = self.ctx_popover.clone();
            let act_c = self.on_action.clone();
            let sw_id = sw.id;
            b.connect_clicked(move |_| {
                fc.set_many(&[target.clone()], Some(sw_id), &rt);
                pop_c.popdown();
                act_c(SidebarAction::FolderColorsChanged);
            });
            swatch_row.append(&b);
        }
        let reset_b = Button::with_label("×");
        reset_b.set_has_frame(false);
        reset_b.set_cursor_from_name(Some("pointer"));
        reset_b.add_css_class("thunder-swatch-btn");
        reset_b.set_tooltip_text(Some("Reset folder color"));
        {
            let fc = self.folder_colors.clone();
            let rt = self.runtime.clone();
            let target = path.to_path_buf();
            let pop_c = self.ctx_popover.clone();
            let act_c = self.on_action.clone();
            reset_b.connect_clicked(move |_| {
                fc.set_many(&[target.clone()], None, &rt);
                pop_c.popdown();
                act_c(SidebarAction::FolderColorsChanged);
            });
        }
        swatch_row.append(&reset_b);
        menu.append(&swatch_row);

        let rect = anchor
            .compute_bounds(&self.widget)
            .map(|b| {
                gtk4::gdk::Rectangle::new(
                    (b.x() as i32) + x,
                    (b.y() as i32) + y,
                    1,
                    1,
                )
            })
            .unwrap_or_else(|| gtk4::gdk::Rectangle::new(x, y, 1, 1));

        self.ctx_popover.set_child(Some(&menu));
        self.ctx_popover.set_pointing_to(Some(&rect));
        self.ctx_popover.popup();
    }
}

#[allow(dead_code)]
fn build_default_roots(extra: &[(String, String, PathBuf)]) -> Vec<(String, String, PathBuf)> {
    let mut roots = Vec::new();
    if let Some(h) = dirs::home_dir() {
        let hname = h
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Home".into());
        roots.push((format!("{hname} (Home)"), "user-home-symbolic".into(), h));
    }
    roots.push((
        "Filesystem Root (/)".into(),
        "drive-harddisk-symbolic".into(),
        PathBuf::from("/"),
    ));
    roots.extend(extra.iter().cloned());
    roots
}

fn section_label(text: &str) -> Label {
    let lbl = Label::new(Some(text));
    lbl.set_xalign(0.0);
    lbl.add_css_class("thunder-section-label");
    lbl
}

fn nav_row(
    label: &str,
    icon_name: &str,
    path: PathBuf,
    on_action: &Rc<dyn Fn(SidebarAction)>,
) -> Button {
    let btn = Button::new();
    btn.set_has_frame(false);
    btn.set_focus_on_click(false);
    btn.set_cursor_from_name(Some("pointer"));
    btn.add_css_class("thunder-sidebar-row");

    let content = GtkBox::new(Orientation::Horizontal, 8);
    content.set_halign(Align::Start);
    let icon = Image::from_icon_name(icon_name);
    let lbl = Label::new(Some(label));
    lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    lbl.set_xalign(0.0);
    content.append(&icon);
    content.append(&lbl);
    btn.set_child(Some(&content));

    let cb = on_action.clone();
    btn.connect_clicked(move |_| cb(SidebarAction::Navigate(path.clone())));
    btn
}

fn clear_box(b: &GtkBox) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}
