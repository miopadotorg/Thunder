// src/ui/tree.rs — The folder tree in the sidebar
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk4::prelude::*;
use gtk4::{
    gdk, gio, glib, Box as GtkBox, GestureClick, Image, Label, ListItem, ListScrollFlags, ListView, Orientation,
    ScrolledWindow, SignalListItemFactory, SingleSelection, TreeExpander, TreeListModel, TreeListRow,
};

use crate::fs::natural_cmp;
use crate::fs::util::display_name;
use crate::ui::context::{AppContext, AppEvent};
use crate::ui::dnd::{drop_target, Dest};
use crate::ui::location::Location;
use crate::ui::sidebar::{select_adaptive_tree_root, SidebarAction};

struct Node {
    path: PathBuf,
    name: String,
    /// Icon of a root; other folders have the usual ones.
    icon: Option<&'static str>,
    /// There are no folders inside.
    leaf: bool,
    children: OnceCell<gio::ListStore>,
    loaded: Cell<bool>,
    loads: Cell<u64>,
}

impl Node {
    fn store(&self) -> gio::ListStore {
        self.children.get_or_init(gio::ListStore::new::<glib::BoxedAnyObject>).clone()
    }
}

fn node_of(obj: &glib::Object) -> Option<Rc<Node>> {
    Some(obj.downcast_ref::<glib::BoxedAnyObject>()?.borrow::<Rc<Node>>().clone())
}

struct Folder {
    name: String,
    path: PathBuf,
    leaf: bool,
}

/// The folders in `dir`. `keep` is listed even if it is hidden, because the user is in it.
fn subfolders(dir: &Path, hidden: bool, keep: Option<&Path>, look_inside: bool) -> Vec<Folder> {
    let dirs_in = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter(|e| match e.file_type() {
            Ok(t) if t.is_symlink() => e.path().is_dir(),
            Ok(t) => t.is_dir(),
            Err(_) => false,
        })
    };
    let hidden_names = if hidden { Default::default() } else { crate::fs::scanner::hidden_list(dir) };
    let shown = |name: &std::ffi::OsStr| hidden || !crate::fs::scanner::is_hidden_name(name, &hidden_names);
    let mut found: Vec<Folder> = dirs_in(dir)
        .filter(|e| shown(&e.file_name()) || keep.is_some_and(|k| k == e.path()))
        .map(|e| {
            let path = e.path();
            let has_dirs = |p: &Path| dirs_in(p).any(|c| hidden || !c.file_name().to_string_lossy().starts_with('.'));
            let on_the_way = keep == Some(&path);
            Folder { name: display_name(&path), leaf: look_inside && !on_the_way && !has_dirs(&path), path }
        })
        .collect();
    found.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    found
}

pub struct FolderTree {
    pub widget: ScrolledWindow,
    ctx: AppContext,
    view: ListView,
    roots: gio::ListStore,
    model: TreeListModel,
    selection: SingleSelection,
    nodes: RefCell<HashMap<PathBuf, Weak<Node>>>,
    cells: RefCell<Vec<glib::WeakRef<ListItem>>>,
    expanders: RefCell<HashMap<ListItem, (TreeListRow, glib::SignalHandlerId)>>,
    show_hidden: Cell<bool>,
    active: RefCell<Option<PathBuf>>,
    reveals: Cell<u64>,
    on_action: Rc<dyn Fn(SidebarAction)>,
    on_menu: Rc<dyn Fn(&gtk4::Widget, &Path, f64, f64)>,
}

impl FolderTree {
    pub fn new(
        ctx: &AppContext,
        show_hidden: bool,
        on_action: Rc<dyn Fn(SidebarAction)>,
        on_menu: Rc<dyn Fn(&gtk4::Widget, &Path, f64, f64)>,
    ) -> Rc<Self> {
        let roots = gio::ListStore::new::<glib::BoxedAnyObject>();
        let model = TreeListModel::new(roots.clone(), false, false, |obj| {
            node_of(obj).filter(|n| !n.leaf).map(|n| n.store().upcast())
        });
        let selection = SingleSelection::builder().model(&model).autoselect(false).can_unselect(true).build();
        let factory = SignalListItemFactory::new();
        let view = ListView::new(Some(selection.clone()), Some(factory.clone()));
        view.add_css_class("thunder-tree");
        let widget = ScrolledWindow::builder().vexpand(true).child(&view).build();
        let tree = Rc::new(Self {
            widget,
            ctx: ctx.clone(),
            view,
            roots,
            model,
            selection,
            nodes: RefCell::default(),
            cells: RefCell::default(),
            expanders: RefCell::default(),
            show_hidden: Cell::new(show_hidden),
            active: RefCell::default(),
            reveals: Cell::new(0),
            on_action,
            on_menu,
        });
        let weak = Rc::downgrade(&tree);
        factory.connect_setup(move |_, item| {
            if let (Some(t), Some(item)) = (weak.upgrade(), item.downcast_ref::<ListItem>()) {
                t.setup(item);
            }
        });
        let weak = Rc::downgrade(&tree);
        factory.connect_bind(move |_, item| {
            if let (Some(t), Some(item)) = (weak.upgrade(), item.downcast_ref::<ListItem>()) {
                t.bind(item);
            }
        });
        let weak = Rc::downgrade(&tree);
        factory.connect_unbind(move |_, item| {
            if let (Some(t), Some(item)) = (weak.upgrade(), item.downcast_ref::<ListItem>()) {
                if let Some((row, id)) = t.expanders.borrow_mut().remove(item) {
                    row.disconnect(id);
                }
            }
        });
        let weak = Rc::downgrade(&tree);
        tree.view.connect_activate(move |_, pos| {
            let Some(t) = weak.upgrade() else { return };
            if let Some(n) = t.model.item(pos).and_downcast::<TreeListRow>().and_then(|r| r.item()).and_then(|o| node_of(&o)) {
                t.open(&n.path);
            }
        });
        tree
    }

    fn open(&self, path: &Path) {
        (self.on_action)(SidebarAction::Open(Location::from_path(path, self.ctx.home_trash())));
    }

    fn setup(self: &Rc<Self>, item: &ListItem) {
        let row = GtkBox::new(Orientation::Horizontal, 6);
        row.append(&Image::builder().pixel_size(16).build());
        row.append(&Label::builder().xalign(0.0).hexpand(true).build());
        let expander = TreeExpander::new();
        expander.set_child(Some(&row));
        expander.set_hexpand(true);
        item.set_child(Some(&expander));

        let node = {
            let item = item.downgrade();
            move || node_of(&item.upgrade()?.item().and_downcast::<TreeListRow>()?.item()?)
        };
        let click = GestureClick::builder().button(0).build();
        let (weak, n) = (Rc::downgrade(self), node.clone());
        click.connect_released(move |g, _, x, y| {
            let (Some(t), Some(n)) = (weak.upgrade(), n()) else { return };
            let ctrl = g.current_event_state().contains(gdk::ModifierType::CONTROL_MASK);
            match g.current_button() {
                gdk::BUTTON_PRIMARY if !ctrl => t.open(&n.path),
                gdk::BUTTON_PRIMARY | gdk::BUTTON_MIDDLE => {
                    (t.on_action)(SidebarAction::OpenInTab(Location::Dir(n.path.clone())));
                }
                gdk::BUTTON_SECONDARY => {
                    if let Some(w) = g.widget() {
                        (t.on_menu)(&w, &n.path, x, y);
                    }
                }
                _ => {}
            }
        });
        row.add_controller(click);
        expander.add_controller(drop_target(&self.ctx, move |_, _, _| Some(Dest::Folder(node()?.path.clone()))));
        let mut cells = self.cells.borrow_mut();
        cells.retain(|c| c.upgrade().is_some());
        cells.push(item.downgrade());
    }

    fn bind(self: &Rc<Self>, item: &ListItem) {
        let (Some(row), Some(expander)) = (item.item().and_downcast::<TreeListRow>(), item.child().and_downcast::<TreeExpander>())
        else {
            return;
        };
        expander.set_list_row(Some(&row));
        self.show(item);
        let weak = Rc::downgrade(self);
        let id = row.connect_expanded_notify(move |row| {
            let (Some(t), Some(n)) = (weak.upgrade(), row.item().and_then(|o| node_of(&o))) else { return };
            if row.is_expanded() {
                glib::spawn_future_local(async move { t.load(&n).await });
            }
        });
        if let Some((row, id)) = self.expanders.borrow_mut().insert(item.clone(), (row, id)) {
            row.disconnect(id);
        }
    }

    fn show(&self, item: &ListItem) {
        let Some(expander) = item.child().and_downcast::<TreeExpander>() else { return };
        let Some(node) = item.item().and_downcast::<TreeListRow>().and_then(|r| r.item()).and_then(|o| node_of(&o)) else {
            return;
        };
        let image = expander.child().and_then(|r| r.first_child()).and_downcast::<Image>();
        let label = expander.child().and_then(|r| r.last_child()).and_downcast::<Label>();
        if let (Some(image), Some(label)) = (image, label) {
            match node.icon {
                Some(name) => image.set_icon_name(Some(name)),
                None => self.ctx.set_folder_icon(&image, &node.path, 16),
            }
            label.set_text(&node.name);
        }
    }

    /// The folder in `dir` that leads to where the user is.
    fn on_the_way(&self, dir: &Path) -> Option<PathBuf> {
        let active = self.active.borrow();
        let next = active.as_ref()?.strip_prefix(dir).ok()?.components().next()?;
        Some(dir.join(next))
    }

    async fn load(&self, node: &Rc<Node>) {
        let turn = node.loads.get() + 1;
        node.loads.set(turn);
        let (dir, hidden, keep) = (node.path.clone(), self.show_hidden.get(), self.on_the_way(&node.path));
        let near = !self.ctx.runtime.mounts.is_remote_path(&dir);
        let Some(found) = self.ctx.blocking(move || subfolders(&dir, hidden, keep.as_deref(), near)).await else { return };
        if node.loads.get() != turn && node.loaded.get() {
            return;
        }
        let store = node.store();
        let mut old: HashMap<PathBuf, glib::Object> = HashMap::new();
        for obj in store.iter::<glib::Object>().flatten() {
            if let Some(n) = node_of(&obj) {
                old.insert(n.path.clone(), obj);
            }
        }
        let mut nodes = self.nodes.borrow_mut();
        let wanted: Vec<glib::Object> = found
            .into_iter()
            .map(|f| {
                // An open folder stays open, even if it became empty.
                let same = |o: &glib::Object| node_of(o).is_some_and(|n| n.leaf == f.leaf || n.loaded.get());
                if let Some(obj) = old.remove(&f.path).filter(same) {
                    return obj;
                }
                let (path, name, leaf) = (f.path, f.name, f.leaf);
                let n = new_node(path.clone(), name, None, leaf);
                nodes.insert(path, Rc::downgrade(&n));
                glib::BoxedAnyObject::new(n).upcast()
            })
            .collect();
        nodes.retain(|_, n| n.strong_count() > 0);
        drop(nodes);
        // Change only what is different, so that open folders stay open.
        let keep: HashSet<&glib::Object> = wanted.iter().collect();
        let mut i = 0;
        while let Some(obj) = store.item(i) {
            if keep.contains(&obj) { i += 1 } else { store.remove(i) }
        }
        for (i, obj) in wanted.iter().enumerate() {
            if store.item(i as u32).as_ref() != Some(obj) {
                if let Some(at) = store.find(obj) {
                    store.remove(at);
                }
                store.insert(i as u32, obj);
            }
        }
        node.loaded.set(true);
    }

    /// Opens the tree down to `target` and marks it. Without a target, nothing is marked.
    pub fn set_active(self: &Rc<Self>, target: Option<&Path>) {
        let turn = self.reveals.get() + 1;
        self.reveals.set(turn);
        self.active.replace(target.map(Path::to_path_buf));
        let Some(target) = target else {
            self.selection.set_selected(gtk4::INVALID_LIST_POSITION);
            return;
        };
        let home = dirs::home_dir();
        let (label, icon, root) = select_adaptive_tree_root(target, home.as_deref());
        let current = self.roots.item(0).and_then(|o| node_of(&o));
        if current.is_none_or(|n| n.path != root) {
            let node = new_node(root.clone(), label, Some(icon), false);
            self.nodes.borrow_mut().clear();
            self.nodes.borrow_mut().insert(root.clone(), Rc::downgrade(&node));
            self.roots.splice(0, self.roots.n_items(), &[glib::BoxedAnyObject::new(node)]);
        }
        let (tree, target) = (self.clone(), target.to_path_buf());
        glib::spawn_future_local(async move {
            let Some(mut row) = tree.model.child_row(0) else { return };
            let mut path = root;
            for part in target.strip_prefix(&path).map(Path::to_path_buf).unwrap_or_default().components() {
                let Some(node) = row.item().and_then(|o| node_of(&o)) else { return };
                path.push(part);
                let find = || {
                    let mut items = node.store().iter::<glib::Object>().flatten().collect::<Vec<_>>().into_iter();
                    items.position(|o| node_of(&o).is_some_and(|n| n.path == path))
                };
                if !node.loaded.get() || find().is_none() {
                    tree.load(&node).await;
                }
                if tree.reveals.get() != turn {
                    return;
                }
                row.set_expanded(true);
                let Some(next) = find().and_then(|i| row.child_row(i as u32)) else { break };
                row = next;
            }
            if path == target {
                tree.selection.set_selected(row.position());
                tree.view.scroll_to(row.position(), ListScrollFlags::NONE, None);
            } else {
                tree.selection.set_selected(gtk4::INVALID_LIST_POSITION);
            }
            // The folder the user is in shows what it holds.
            if let Some(node) = row.item().and_then(|o| node_of(&o)).filter(|n| !n.leaf) {
                if !node.loaded.get() {
                    tree.load(&node).await;
                }
                if tree.reveals.get() == turn {
                    row.set_expanded(true);
                }
            }
        });
    }

    pub fn set_show_hidden(self: &Rc<Self>, show: bool) {
        if self.show_hidden.replace(show) != show {
            self.reload_where(|_| true);
        }
    }

    fn reload_where(self: &Rc<Self>, wanted: impl Fn(&Node) -> bool) {
        let nodes: Vec<Rc<Node>> = self.nodes.borrow().values().filter_map(Weak::upgrade).collect();
        for n in nodes.into_iter().filter(|n| n.loaded.get() && wanted(n)) {
            let tree = self.clone();
            glib::spawn_future_local(async move { tree.load(&n).await });
        }
    }

    pub fn app_event(self: &Rc<Self>, evt: &AppEvent) {
        match evt {
            AppEvent::FolderColors | AppEvent::Icons => {
                let cells: Vec<_> = self.cells.borrow().iter().filter_map(|c| c.upgrade()).collect();
                cells.iter().for_each(|c| self.show(c));
            }
            AppEvent::DirDirty(dir) => self.dir_changed(dir),
            _ => {}
        }
    }

    /// Reads a folder again if it is part of the tree. The folder above it is read as well, as it
    /// knows whether there is anything to open.
    pub fn dir_changed(self: &Rc<Self>, dir: &Path) {
        let up = dir.parent();
        self.reload_where(|n| n.path == dir || Some(n.path.as_path()) == up);
    }
}

fn new_node(path: PathBuf, name: String, icon: Option<&'static str>, leaf: bool) -> Rc<Node> {
    Rc::new(Node {
        path,
        name,
        icon,
        leaf,
        children: OnceCell::new(),
        loaded: Cell::new(false),
        loads: Cell::new(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_folders_and_knows_the_empty_ones() {
        let tmp = tempfile::tempdir().unwrap();
        for d in ["b10", "b9/inner", ".secret/x", "c/.hidden"] {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        std::fs::write(tmp.path().join("file"), "").unwrap();
        std::os::unix::fs::symlink("b9", tmp.path().join("link")).unwrap();
        let list = |hidden, keep: Option<&Path>| -> Vec<(String, bool)> {
            subfolders(tmp.path(), hidden, keep, true).into_iter().map(|f| (f.name, f.leaf)).collect()
        };
        let named = |l: &[(&str, bool)]| l.iter().map(|(n, x)| (n.to_string(), *x)).collect::<Vec<_>>();
        assert_eq!(list(false, None), named(&[("b9", false), ("b10", true), ("c", true), ("link", false)]));
        let secret = tmp.path().join(".secret");
        assert!(list(false, Some(&secret)).contains(&(".secret".into(), false)));
        assert!(list(true, None).contains(&("c".into(), false)));
    }
}
