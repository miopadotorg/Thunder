// src/ui/pane.rs — Tabbed virtualized file pane (ColumnView + GridView sharing GListModel),
// inline archive browsing, Ctrl+F fuzzy filter / recursive search, inotify auto-refresh,
// middle-click tab close, drag-to-reorder tabs, and dynamic custom action context menu.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, ColumnView, ColumnViewColumn, CustomFilter, CustomSorter,
    DragSource, DropTarget, FilterListModel, GestureClick, GridView, Image, Label, ListItem,
    MultiSelection, Orientation, Popover, ScrolledWindow, SearchEntry, SignalListItemFactory,
    SortListModel, Stack, ToggleButton,
};

use crate::config::actions::{spawn_action, CustomAction};
use crate::config::folder_colors::{FolderColorStore, FOLDER_SWATCHES};
use crate::config::XdgPaths;
use crate::fs::archive::{detect_archive_format, extract_archive, list_archive_dir};
use crate::fs::ops::FileOpKind;
use crate::fs::scanner::{query_disk_usage, scan_directory_batched, ScanEvent};
use crate::fs::search::{fuzzy_score, recursive_search_async, SearchEvent};
use crate::fs::watcher::{watch_directory, WatchEvent};
use crate::fs::{compare_entries, DiskUsage, FileEntry, FileKind, SortColumn, SortOrder};
use crate::runtime::RuntimeHub;
use crate::ui::dialogs::{open_bulk_renamer, open_properties_dialog, open_with_dialog};
use crate::ui::file_object::ThunderFileObject;
use crate::ui::pathbar::{PathBar, PathBarAction};
use crate::ui::{make_swatch_button, FolderIconCache};

#[derive(Debug, Clone)]
pub struct TabState {
    pub path: PathBuf,
    pub back_stack: Vec<PathBuf>,
    pub forward_stack: Vec<PathBuf>,
    pub archive_root: Option<PathBuf>,
    pub archive_inner: String,
}

impl TabState {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            archive_root: None,
            archive_inner: String::new(),
        }
    }

    pub fn title(&self) -> String {
        if let Some(arch) = &self.archive_root {
            return arch
                .file_name()
                .map(|n| format!("📦 {}", n.to_string_lossy()))
                .unwrap_or_else(|| "Archive".into());
        }
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into())
    }
}

#[derive(Debug, Clone)]
pub enum PaneSignal {
    Focused,
    StateChanged,
    PathChanged(PathBuf),
    SelectionChanged(Vec<FileEntry>),
    DispatchCommand(String),
    ClipboardSet { paths: Vec<PathBuf>, cut: bool },
    ClipboardPaste { dest_dir: PathBuf },
    FolderColorsChanged,
    Toast(String),
}

#[derive(Clone)]
pub struct FilePane {
    pub widget: GtkBox,
    tabs_bar: GtkBox,
    pathbar: PathBar,
    filter_bar: GtkBox,
    filter_entry: SearchEntry,
    recursive_toggle: ToggleButton,
    match_lbl: Label,
    archive_banner: GtkBox,
    archive_lbl: Label,
    view_stack: Stack,
    column_view: ColumnView,
    grid_view: GridView,
    store: gio::ListStore,
    filter_model: FilterListModel,
    selection: MultiSelection,
    sorter: CustomSorter,

    tabs: Rc<RefCell<Vec<TabState>>>,
    active_tab: Rc<Cell<usize>>,
    show_hidden: Rc<Cell<bool>>,
    sort_col: Rc<Cell<SortColumn>>,
    sort_order: Rc<Cell<SortOrder>>,
    filter_query: Rc<RefCell<String>>,
    scan_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>>,
    watch_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>>,
    disk_usage: Rc<Cell<Option<DiskUsage>>>,

    runtime: RuntimeHub,
    actions: Rc<RefCell<Vec<CustomAction>>>,
    xdg: XdgPaths,
    folder_colors: FolderColorStore,
    icon_cache: FolderIconCache,
    on_signal: Rc<dyn Fn(PaneSignal)>,
    on_pathbar_action: Rc<dyn Fn(PathBarAction)>,
    context_popover: Popover,
}

impl FilePane {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        initial_tabs: Vec<PathBuf>,
        initial_active: usize,
        show_hidden: bool,
        view_mode: &str,
        sort_col: SortColumn,
        sort_order: SortOrder,
        folders_first: bool,
        runtime: RuntimeHub,
        actions: Rc<RefCell<Vec<CustomAction>>>,
        xdg: XdgPaths,
        folder_colors: FolderColorStore,
        default_folder_color: Rc<RefCell<String>>,
        icon_cache: FolderIconCache,
        on_signal: impl Fn(PaneSignal) + 'static,
    ) -> Self {
        let on_signal = Rc::new(on_signal);
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("thunder-pane");
        root.set_hexpand(true);
        root.set_vexpand(true);

        // Focus detection on click
        let focus_click = GestureClick::new();
        {
            let sig = on_signal.clone();
            focus_click.connect_pressed(move |_, _, _, _| sig(PaneSignal::Focused));
        }
        root.add_controller(focus_click);

        let initial_list = if initial_tabs.is_empty() {
            vec![dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))]
        } else {
            initial_tabs
        };
        let active_idx = initial_active.min(initial_list.len().saturating_sub(1));
        let tab_states: Vec<TabState> = initial_list.into_iter().map(TabState::new).collect();
        let initial_path = tab_states[active_idx].path.clone();

        // Tab bar
        let tabs_scroll = ScrolledWindow::new();
        tabs_scroll.set_vexpand(false);
        tabs_scroll.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Never);
        let tabs_bar = GtkBox::new(Orientation::Horizontal, 4);
        tabs_bar.add_css_class("thunder-tabbar");
        tabs_scroll.set_child(Some(&tabs_bar));
        root.append(&tabs_scroll);

        // Path bar placeholder callback patched after constructing `FilePane`
        let pb_holder: Rc<RefCell<Option<FilePane>>> = Rc::new(RefCell::new(None));
        let on_pb_action: Rc<dyn Fn(PathBarAction)> = {
            let holder = pb_holder.clone();
            let sig = on_signal.clone();
            Rc::new(move |act| match act {
                PathBarAction::Navigate(p) => {
                    if let Some(pane) = holder.borrow().as_ref() {
                        pane.navigate_to(p, true);
                    }
                }
                PathBarAction::Command(cmd) => sig(PaneSignal::DispatchCommand(cmd)),
            })
        };

        let pathbar = PathBar::new(&initial_path, runtime.clone(), {
            let cb = on_pb_action.clone();
            move |act| cb(act)
        });
        pathbar.widget.set_vexpand(false);
        pathbar.widget.set_margin_start(6);
        pathbar.widget.set_margin_end(6);
        pathbar.widget.set_margin_top(4);
        pathbar.widget.set_margin_bottom(4);
        root.append(&pathbar.widget);

        // Filter / recursive search bar (Ctrl+F)
        let filter_bar = GtkBox::new(Orientation::Horizontal, 6);
        filter_bar.add_css_class("thunder-filter-bar");
        filter_bar.set_visible(false);
        let filter_entry = SearchEntry::new();
        filter_entry.set_hexpand(true);
        filter_entry.set_placeholder_text(Some("Fuzzy filter folder… (Esc to close)"));
        let recursive_toggle = ToggleButton::with_label("Recursive");
        let match_lbl = Label::new(None);
        match_lbl.add_css_class("thunder-badge");
        let close_filter_btn = Button::from_icon_name("window-close-symbolic");
        close_filter_btn.set_has_frame(false);
        filter_bar.append(&filter_entry);
        filter_bar.append(&recursive_toggle);
        filter_bar.append(&match_lbl);
        filter_bar.append(&close_filter_btn);
        root.append(&filter_bar);

        // Archive browsing banner
        let archive_banner = GtkBox::new(Orientation::Horizontal, 8);
        archive_banner.add_css_class("thunder-archive-banner");
        archive_banner.set_visible(false);
        let archive_lbl = Label::new(Some("Browsing archive"));
        archive_lbl.set_hexpand(true);
        archive_lbl.set_xalign(0.0);
        let extract_btn = Button::with_label("Extract Here");
        let exit_arch_btn = Button::with_label("Exit Archive");
        archive_banner.append(&archive_lbl);
        archive_banner.append(&extract_btn);
        archive_banner.append(&exit_arch_btn);
        root.append(&archive_banner);

        // Shared virtualized model pipeline: ListStore -> FilterListModel -> SortListModel -> MultiSelection
        let store = gio::ListStore::new::<ThunderFileObject>();
        let filter_query = Rc::new(RefCell::new(String::new()));
        let filter = CustomFilter::new({
            let fq = filter_query.clone();
            move |obj| {
                let q = fq.borrow();
                if q.is_empty() {
                    return true;
                }
                let fo = obj.downcast_ref::<ThunderFileObject>().unwrap();
                fuzzy_score(&q, &fo.name()).is_some()
            }
        });
        let filter_model = FilterListModel::new(Some(store.clone()), Some(filter.clone()));

        let sort_col_rc = Rc::new(Cell::new(sort_col));
        let sort_order_rc = Rc::new(Cell::new(sort_order));
        let sorter = CustomSorter::new({
            let sc = sort_col_rc.clone();
            let so = sort_order_rc.clone();
            move |a, b| {
                let ea = a.downcast_ref::<ThunderFileObject>().unwrap().entry();
                let eb = b.downcast_ref::<ThunderFileObject>().unwrap().entry();
                compare_entries(&ea, &eb, sc.get(), so.get(), folders_first).into()
            }
        });
        let sort_model = SortListModel::new(Some(filter_model.clone()), Some(sorter.clone()));
        let selection = MultiSelection::new(Some(sort_model));

        // Virtualized ColumnView (list mode)
        let column_view = ColumnView::new(Some(selection.clone()));
        column_view.set_hexpand(true);
        column_view.set_vexpand(true);
        column_view.set_show_column_separators(false);
        column_view.set_show_row_separators(false);

        // Name column (with icon/thumbnail)
        let name_factory = SignalListItemFactory::new();
        name_factory.connect_setup(|_, obj| {
            let item = obj.downcast_ref::<ListItem>().unwrap();
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.set_margin_start(4);
            row.set_margin_end(4);
            let icon = Image::new();
            icon.set_pixel_size(22);
            let dot = Image::new();
            dot.set_pixel_size(10);
            dot.set_valign(Align::Center);
            dot.set_visible(false);
            let lbl = Label::new(None);
            lbl.set_xalign(0.0);
            lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            lbl.set_hexpand(true);
            row.append(&icon);
            row.append(&dot);
            row.append(&lbl);
            item.set_child(Some(&row));
        });
        let rt_for_list = runtime.clone();
        let fc_list = folder_colors.clone();
        let def_list = default_folder_color.clone();
        let cache_list = icon_cache.clone();
        name_factory.connect_bind(move |_, obj| {
            let item = obj.downcast_ref::<ListItem>().unwrap();
            let fo = item.item().and_downcast::<ThunderFileObject>().unwrap();
            let row = item.child().and_downcast::<GtkBox>().unwrap();
            let icon = row.first_child().and_downcast::<Image>().unwrap();
            let dot = icon.next_sibling().and_downcast::<Image>().unwrap();
            let lbl = dot.next_sibling().and_downcast::<Label>().unwrap();
            let entry = fo.entry();
            lbl.set_text(&entry.name);

            dot.set_visible(false);

            if entry.is_dir {
                if let Some(tag) = fc_list.explicit_swatch(&entry.path) {
                    let dot_tex = cache_list.get_or_render_dot(tag.id, tag.tab_rgb, 14, false);
                    dot.set_paintable(Some(&dot_tex));
                    dot.set_visible(true);
                }
                let def_col = def_list.borrow().clone();
                if let Some(sw) = fc_list.effective_swatch(&entry.path, &def_col) {
                    let tex = cache_list.get_or_render(sw, 28);
                    icon.set_paintable(Some(&tex));
                } else {
                    icon.set_icon_name(Some(&entry.icon_name));
                }
            } else if let Some(tex) = fo.thumbnail() {
                icon.set_paintable(Some(&tex));
            } else {
                icon.set_icon_name(Some(&entry.icon_name));
                request_thumbnail_async(fo, entry, icon, &rt_for_list);
            }
        });
        let name_col = ColumnViewColumn::new(Some("Name"), Some(name_factory));
        name_col.set_expand(true);
        name_col.set_resizable(true);
        column_view.append_column(&name_col);

        for (title, kind) in [("Size", 1u8), ("Modified", 2), ("Type", 3)] {
            let f = SignalListItemFactory::new();
            f.connect_setup(move |_, obj| {
                let item = obj.downcast_ref::<ListItem>().unwrap();
                let lbl = Label::new(None);
                lbl.set_xalign(if kind == 1 { 1.0 } else { 0.0 });
                lbl.set_margin_start(6);
                lbl.set_margin_end(6);
                lbl.add_css_class("dim-label");
                item.set_child(Some(&lbl));
            });
            f.connect_bind(move |_, obj| {
                let item = obj.downcast_ref::<ListItem>().unwrap();
                let fo = item.item().and_downcast::<ThunderFileObject>().unwrap();
                let lbl = item.child().and_downcast::<Label>().unwrap();
                match kind {
                    1 => lbl.set_text(&fo.size_display()),
                    2 => lbl.set_text(&fo.modified_display()),
                    _ => lbl.set_text(&fo.type_display()),
                }
            });
            let col = ColumnViewColumn::new(Some(title), Some(f));
            col.set_resizable(true);
            col.set_fixed_width(match kind {
                1 => 95,
                2 => 145,
                _ => 150,
            });
            column_view.append_column(&col);
        }

        // Virtualized GridView (icon/thumbnail mode)
        let grid_factory = SignalListItemFactory::new();
        grid_factory.connect_setup(|_, obj| {
            let item = obj.downcast_ref::<ListItem>().unwrap();
            let card = GtkBox::new(Orientation::Vertical, 4);
            card.add_css_class("thunder-grid-card");
            card.set_halign(Align::Center);
            card.set_margin_start(4);
            card.set_margin_end(4);
            card.set_margin_top(4);
            card.set_margin_bottom(4);
            card.set_width_request(112);
            let icon = Image::new();
            icon.set_pixel_size(72);
            let lbl = Label::new(None);
            lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            lbl.set_max_width_chars(14);
            lbl.set_justify(gtk4::Justification::Center);
            card.append(&icon);
            card.append(&lbl);
            item.set_child(Some(&card));
        });
        let rt_for_grid = runtime.clone();
        let fc_grid = folder_colors.clone();
        let def_grid = default_folder_color.clone();
        let cache_grid = icon_cache.clone();
        grid_factory.connect_bind(move |_, obj| {
            let item = obj.downcast_ref::<ListItem>().unwrap();
            let fo = item.item().and_downcast::<ThunderFileObject>().unwrap();
            let card = item.child().and_downcast::<GtkBox>().unwrap();
            let icon = card.first_child().and_downcast::<Image>().unwrap();
            let lbl = icon.next_sibling().and_downcast::<Label>().unwrap();
            let entry = fo.entry();
            lbl.set_text(&entry.name);
            if entry.is_dir {
                let def_col = def_grid.borrow().clone();
                if let Some(sw) = fc_grid.effective_swatch(&entry.path, &def_col) {
                    let tex = cache_grid.get_or_render(sw, 96);
                    icon.set_paintable(Some(&tex));
                } else {
                    icon.set_icon_name(Some(&entry.icon_name));
                }
            } else if let Some(tex) = fo.thumbnail() {
                icon.set_paintable(Some(&tex));
            } else {
                icon.set_icon_name(Some(&entry.icon_name));
                request_thumbnail_async(fo, entry, icon, &rt_for_grid);
            }
        });
        let grid_view = GridView::new(Some(selection.clone()), Some(grid_factory));
        grid_view.set_max_columns(12);
        grid_view.set_min_columns(2);

        let list_scroll = ScrolledWindow::new();
        list_scroll.set_vexpand(true);
        list_scroll.set_hexpand(true);
        list_scroll.set_child(Some(&column_view));

        let grid_scroll = ScrolledWindow::new();
        grid_scroll.set_vexpand(true);
        grid_scroll.set_hexpand(true);
        grid_scroll.set_child(Some(&grid_view));

        let view_stack = Stack::new();
        view_stack.set_vexpand(true);
        view_stack.set_hexpand(true);
        view_stack.add_named(&list_scroll, Some("list"));
        view_stack.add_named(&grid_scroll, Some("grid"));
        view_stack.set_visible_child_name(if view_mode == "grid" { "grid" } else { "list" });
        root.append(&view_stack);

        let context_popover = Popover::new();
        context_popover.set_parent(&view_stack);
        context_popover.set_has_arrow(false);

        let pane = Self {
            widget: root,
            tabs_bar,
            pathbar,
            filter_bar,
            filter_entry,
            recursive_toggle,
            match_lbl,
            archive_banner,
            archive_lbl,
            view_stack,
            column_view,
            grid_view,
            store,
            filter_model,
            selection,
            sorter,
            tabs: Rc::new(RefCell::new(tab_states)),
            active_tab: Rc::new(Cell::new(active_idx)),
            show_hidden: Rc::new(Cell::new(show_hidden)),
            sort_col: sort_col_rc,
            sort_order: sort_order_rc,
            filter_query,
            scan_cancel: Rc::new(RefCell::new(None)),
            watch_cancel: Rc::new(RefCell::new(None)),
            disk_usage: Rc::new(Cell::new(None)),
            runtime,
            actions,
            xdg,
            folder_colors,
            icon_cache,
            on_signal,
            on_pathbar_action: on_pb_action,
            context_popover,
        };

        *pb_holder.borrow_mut() = Some(pane.clone());

        // Selection change updates status bar and preview inspector
        {
            let p = pane.clone();
            pane.selection.connect_selection_changed(move |_, _, _| {
                (p.on_signal)(PaneSignal::StateChanged);
                (p.on_signal)(PaneSignal::SelectionChanged(p.selected_entries()));
            });
        }

        // Row/item activation (double-click / Enter)
        {
            let p = pane.clone();
            pane.column_view.connect_activate(move |_, pos| p.activate_index(pos));
        }
        {
            let p = pane.clone();
            pane.grid_view.connect_activate(move |_, pos| p.activate_index(pos));
        }

        // Right-click context menu on view stack
        let rclick = GestureClick::new();
        rclick.set_button(3);
        {
            let p = pane.clone();
            rclick.connect_pressed(move |_, _, x, y| {
                p.show_context_menu(x as i32, y as i32);
            });
        }
        pane.view_stack.add_controller(rclick);

        // External cross-app Drag & Drop (accept files dropped from browsers, Thunar, other panes)
        let file_drop = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY | gdk::DragAction::MOVE);
        {
            let p = pane.clone();
            file_drop.connect_drop(move |_, value, _, _| {
                let Ok(file_list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let sources: Vec<PathBuf> = file_list
                    .files()
                    .into_iter()
                    .filter_map(|gf| gf.path())
                    .collect();
                if sources.is_empty() {
                    return false;
                }
                let dest_dir = p.current_dir();
                p.runtime.ops.submit(FileOpKind::Copy { sources, dest_dir });
                true
            });
        }
        pane.view_stack.add_controller(file_drop);

        // Filter bar wiring
        {
            let p = pane.clone();
            let f = filter.clone();
            pane.filter_entry.connect_search_changed(move |e| {
                let q = e.text().to_string();
                *p.filter_query.borrow_mut() = q.clone();
                if p.recursive_toggle.is_active() && !q.is_empty() {
                    p.run_recursive_search(q);
                } else {
                    f.changed(gtk4::FilterChange::Different);
                    p.match_lbl.set_text(&format!("{} shown", p.filter_model.n_items()));
                }
            });
        }
        {
            let p = pane.clone();
            pane.recursive_toggle.connect_toggled(move |b| {
                let q = p.filter_entry.text().to_string();
                if b.is_active() && !q.is_empty() {
                    p.run_recursive_search(q);
                } else if !b.is_active() {
                    p.reload();
                }
            });
        }
        {
            let p = pane.clone();
            close_filter_btn.connect_clicked(move |_| p.hide_filter());
        }

        // Archive banner buttons
        {
            let p = pane.clone();
            exit_arch_btn.connect_clicked(move |_| p.exit_archive());
        }
        {
            let p = pane.clone();
            extract_btn.connect_clicked(move |_| p.extract_current_archive());
        }

        pane.rebuild_tabs();
        pane.reload();
        pane
    }

    pub fn set_active_style(&self, active: bool) {
        if active {
            self.widget.add_css_class("thunder-pane-active");
        } else {
            self.widget.remove_css_class("thunder-pane-active");
        }
    }

    pub fn current_dir(&self) -> PathBuf {
        self.tabs.borrow()[self.active_tab.get()].path.clone()
    }

    pub fn tab_paths(&self) -> Vec<PathBuf> {
        self.tabs.borrow().iter().map(|t| t.path.clone()).collect()
    }

    pub fn active_tab_index(&self) -> usize {
        self.active_tab.get()
    }

    pub fn item_count(&self) -> u32 {
        self.selection.n_items()
    }

    pub fn disk_free(&self) -> Option<u64> {
        self.disk_usage.get().map(|d| d.available_bytes)
    }

    pub fn disk_usage(&self) -> Option<DiskUsage> {
        self.disk_usage.get()
    }

    pub fn toggle_sort(&self, col: SortColumn) {
        if self.sort_col.get() == col {
            self.sort_order.set(self.sort_order.get().toggle());
        } else {
            self.sort_col.set(col);
            self.sort_order.set(SortOrder::Ascending);
        }
        self.sorter.changed(gtk4::SorterChange::Different);
    }

    pub fn create_new_folder(&self, name: &str) {
        let target = self.current_dir().join(name);
        self.runtime.ops.submit(FileOpKind::Mkdir { path: target });
    }

    pub fn create_new_file(&self, name: &str) {
        let target = self.current_dir().join(name);
        let sig = self.on_signal.clone();
        let pane = self.clone();
        let (tx, rx) = async_channel::bounded(1);
        self.runtime.spawn(async move {
            let res = tokio::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&target)
                .await
                .map(|_| ());
            let _ = tx.send(res).await;
        });
        glib::spawn_future_local(async move {
            if let Ok(res) = rx.recv().await {
                match res {
                    Ok(()) => pane.reload(),
                    Err(e) => sig(PaneSignal::Toast(format!("Create file failed: {e}"))),
                }
            }
        });
    }

    pub fn rename_single(&self, from: PathBuf, new_name: &str) {
        let parent = from.parent().unwrap_or_else(|| std::path::Path::new("/"));
        let to = parent.join(new_name);
        self.runtime.ops.submit(FileOpKind::Rename { from, to });
    }

    pub fn selected_entries(&self) -> Vec<FileEntry> {
        let mut out = Vec::new();
        let bs = self.selection.selection();
        if let Some((mut iter, mut first)) = gtk4::BitsetIter::init_first(&bs) {
            loop {
                if let Some(obj) = self.selection.item(first).and_downcast::<ThunderFileObject>() {
                    out.push(obj.entry());
                }
                match iter.next() {
                    Some(next) => first = next,
                    None => break,
                }
            }
        }
        out
    }

    pub fn move_selection(&self, delta: i32) {
        let count = self.selection.n_items();
        if count == 0 {
            return;
        }
        let bs = self.selection.selection();
        let cur = if bs.is_empty() {
            0i32
        } else {
            bs.minimum() as i32
        };
        let next = (cur + delta).clamp(0, count as i32 - 1) as u32;
        self.selection.select_item(next, true);
        self.column_view.scroll_to(next, None, gtk4::ListScrollFlags::FOCUS, None);
    }

    pub fn select_edge(&self, end: bool) {
        let count = self.selection.n_items();
        if count == 0 {
            return;
        }
        let target = if end { count - 1 } else { 0 };
        self.selection.select_item(target, true);
        self.column_view.scroll_to(target, None, gtk4::ListScrollFlags::FOCUS, None);
    }

    pub fn activate_selected(&self) {
        let bs = self.selection.selection();
        if !bs.is_empty() {
            self.activate_index(bs.minimum());
        }
    }

    pub fn focus_pathbar_edit(&self) {
        self.pathbar.focus_edit();
    }

    pub fn show_filter(&self) {
        self.filter_bar.set_visible(true);
        self.filter_entry.grab_focus();
    }

    pub fn hide_filter(&self) {
        self.filter_bar.set_visible(false);
        self.filter_entry.set_text("");
        self.recursive_toggle.set_active(false);
        *self.filter_query.borrow_mut() = String::new();
        self.match_lbl.set_text("");
    }

    pub fn set_view_mode(&self, mode: &str) {
        self.view_stack
            .set_visible_child_name(if mode == "grid" { "grid" } else { "list" });
    }

    pub fn view_mode(&self) -> String {
        self.view_stack
            .visible_child_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "list".into())
    }

    pub fn set_show_hidden(&self, show: bool) {
        self.show_hidden.set(show);
        self.reload();
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden.get()
    }

    pub fn set_sort(&self, col: SortColumn, order: SortOrder) {
        self.sort_col.set(col);
        self.sort_order.set(order);
        self.sorter.changed(gtk4::SorterChange::Different);
    }

    pub fn sort_column(&self) -> SortColumn {
        self.sort_col.get()
    }

    pub fn sort_order(&self) -> SortOrder {
        self.sort_order.get()
    }

    pub fn open_new_tab(&self, path: PathBuf) {
        self.tabs.borrow_mut().push(TabState::new(path));
        let idx = self.tabs.borrow().len() - 1;
        self.active_tab.set(idx);
        self.rebuild_tabs();
        self.reload();
    }

    pub fn close_tab(&self, idx: usize) {
        let len = self.tabs.borrow().len();
        if len <= 1 || idx >= len {
            return;
        }
        self.tabs.borrow_mut().remove(idx);
        let cur = self.active_tab.get();
        if cur >= self.tabs.borrow().len() {
            self.active_tab.set(self.tabs.borrow().len() - 1);
        }
        self.rebuild_tabs();
        self.reload();
    }

    pub fn go_back(&self) {
        let mut tabs = self.tabs.borrow_mut();
        let tab = &mut tabs[self.active_tab.get()];
        if let Some(prev) = tab.back_stack.pop() {
            let cur = std::mem::replace(&mut tab.path, prev);
            tab.forward_stack.push(cur);
            tab.archive_root = None;
            tab.archive_inner.clear();
            drop(tabs);
            self.rebuild_tabs();
            self.reload();
        }
    }

    pub fn go_forward(&self) {
        let mut tabs = self.tabs.borrow_mut();
        let tab = &mut tabs[self.active_tab.get()];
        if let Some(next) = tab.forward_stack.pop() {
            let cur = std::mem::replace(&mut tab.path, next);
            tab.back_stack.push(cur);
            tab.archive_root = None;
            tab.archive_inner.clear();
            drop(tabs);
            self.rebuild_tabs();
            self.reload();
        }
    }

    pub fn go_up(&self) {
        let (is_arch, inner_empty, parent_arch, parent_dir) = {
            let tabs = self.tabs.borrow();
            let t = &tabs[self.active_tab.get()];
            let p_arch = t
                .archive_inner
                .trim_end_matches('/')
                .rsplit_once('/')
                .map(|(p, _)| p.to_string())
                .unwrap_or_default();
            (
                t.archive_root.is_some(),
                t.archive_inner.is_empty(),
                p_arch,
                t.path.parent().map(|p| p.to_path_buf()),
            )
        };

        if is_arch {
            if inner_empty {
                self.exit_archive();
            } else {
                self.tabs.borrow_mut()[self.active_tab.get()].archive_inner = parent_arch;
                self.reload();
            }
            return;
        }

        if let Some(p) = parent_dir {
            self.navigate_to(p, true);
        }
    }

    pub fn navigate_to(&self, path: PathBuf, push_history: bool) {
        {
            let mut tabs = self.tabs.borrow_mut();
            let tab = &mut tabs[self.active_tab.get()];
            if push_history && tab.path != path {
                let old = tab.path.clone();
                tab.back_stack.push(old);
                tab.forward_stack.clear();
            }
            tab.path = path;
            tab.archive_root = None;
            tab.archive_inner.clear();
        }
        self.rebuild_tabs();
        self.reload();
    }

    fn activate_index(&self, pos: u32) {
        let Some(obj) = self.selection.item(pos).and_downcast::<ThunderFileObject>() else {
            return;
        };
        let entry = obj.entry();

        // Check if currently browsing inside an archive
        let in_archive = self.tabs.borrow()[self.active_tab.get()].archive_root.is_some();
        if in_archive {
            if entry.is_dir {
                let inner = entry.path.to_string_lossy().into_owned();
                self.tabs.borrow_mut()[self.active_tab.get()].archive_inner = inner;
                self.reload();
            }
            return;
        }

        if entry.is_dir {
            self.navigate_to(entry.path, true);
        } else if detect_archive_format(&entry.path).is_some() {
            // Inline virtual archive browsing
            let mut tabs = self.tabs.borrow_mut();
            let tab = &mut tabs[self.active_tab.get()];
            tab.archive_root = Some(entry.path);
            tab.archive_inner.clear();
            drop(tabs);
            self.rebuild_tabs();
            self.reload();
        } else {
            // Open with Freedesktop default app asynchronously
            let p = entry.path.clone();
            self.runtime.spawn(async move {
                let _ = tokio::process::Command::new("xdg-open")
                    .arg(&p)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            });
        }
    }

    fn exit_archive(&self) {
        let mut tabs = self.tabs.borrow_mut();
        let tab = &mut tabs[self.active_tab.get()];
        tab.archive_root = None;
        tab.archive_inner.clear();
        drop(tabs);
        self.rebuild_tabs();
        self.reload();
    }

    fn extract_current_archive(&self) {
        let arch = self.tabs.borrow()[self.active_tab.get()].archive_root.clone();
        let Some(arch_path) = arch else { return };
        let dest = self.current_dir();
        let (tx, rx) = async_channel::bounded(1);
        self.runtime.spawn(async move {
            let _ = tx.send(extract_archive(arch_path, dest).await).await;
        });
        let sig = self.on_signal.clone();
        let pane = self.clone();
        glib::spawn_future_local(async move {
            if let Ok(res) = rx.recv().await {
                match res {
                    Ok(n) => {
                        sig(PaneSignal::Toast(format!("Extracted {n} item(s)")));
                        pane.exit_archive();
                    }
                    Err(e) => sig(PaneSignal::Toast(format!("Extract failed: {e}"))),
                }
            }
        });
    }

    pub fn refresh_icons(&self) {
        // GTK4 ColumnView/GridView skips re-binding when the GObject pointer is unchanged,
        // so rebuild fresh ThunderFileObject wrappers (preserving cached image thumbnails
        // and selection) and splice them back in for an instant zero-I/O repaint.
        let n = self.store.n_items();
        if n == 0 {
            return;
        }
        let selected_paths: std::collections::HashSet<PathBuf> = self
            .selected_entries()
            .into_iter()
            .map(|e| e.path)
            .collect();

        let mut fresh = Vec::with_capacity(n as usize);
        for i in 0..n {
            if let Some(old) = self.store.item(i).and_downcast::<ThunderFileObject>() {
                let obj = ThunderFileObject::new(old.entry());
                if let Some(tex) = old.thumbnail() {
                    obj.set_thumbnail(tex);
                }
                fresh.push(obj);
            }
        }
        self.store.splice(0, n, &fresh);

        if !selected_paths.is_empty() {
            let total = self.selection.n_items();
            for pos in 0..total {
                if let Some(obj) = self.selection.item(pos).and_downcast::<ThunderFileObject>() {
                    if selected_paths.contains(&obj.entry().path) {
                        self.selection.select_item(pos, false);
                    }
                }
            }
        }
    }

    pub fn reload(&self) {
        // Cancel previous scan & watcher immediately so stale batches never arrive.
        if let Some(c) = self.scan_cancel.borrow_mut().take() {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(c) = self.watch_cancel.borrow_mut().take() {
            c.store(true, Ordering::Relaxed);
        }

        let (path, arch_root, arch_inner) = {
            let t = &self.tabs.borrow()[self.active_tab.get()];
            (t.path.clone(), t.archive_root.clone(), t.archive_inner.clone())
        };

        self.store.remove_all();

        if let Some(archive_path) = arch_root {
            self.archive_banner.set_visible(true);
            self.archive_lbl.set_text(&format!(
                "Browsing archive: {}",
                archive_path.file_name().unwrap_or_default().to_string_lossy()
            ));
            self.pathbar
                .set_path(&archive_path, Some(&arch_inner), &self.on_pathbar_action);

            let (tx, rx) = async_channel::bounded(1);
            self.runtime.spawn(async move {
                let _ = tx.send(list_archive_dir(archive_path, arch_inner).await).await;
            });
            let store = self.store.clone();
            let sig = self.on_signal.clone();
            glib::spawn_future_local(async move {
                if let Ok(res) = rx.recv().await {
                    match res {
                        Ok(entries) => {
                            let objs: Vec<ThunderFileObject> =
                                entries.into_iter().map(ThunderFileObject::new).collect();
                            store.splice(0, 0, &objs);
                        }
                        Err(e) => sig(PaneSignal::Toast(format!("Archive error: {e}"))),
                    }
                    sig(PaneSignal::StateChanged);
                }
            });
            return;
        }

        self.archive_banner.set_visible(false);
        self.pathbar.set_path(&path, None, &self.on_pathbar_action);
        (self.on_signal)(PaneSignal::PathChanged(path.clone()));

        let cancel = Arc::new(AtomicBool::new(false));
        *self.scan_cancel.borrow_mut() = Some(cancel.clone());
        let (tx, rx) = async_channel::unbounded();
        let show_hidden = self.show_hidden.get();
        let is_remote = self.runtime.mounts.is_remote_path(&path);
        let timeout = is_remote.then_some(self.runtime.remote_timeout);
        let scan_path = path.clone();

        self.runtime.spawn(async move {
            scan_directory_batched(scan_path, show_hidden, timeout, cancel, tx).await;
        });

        let store = self.store.clone();
        let sig = self.on_signal.clone();
        let my_cancel = self.scan_cancel.borrow().clone();
        glib::spawn_future_local(async move {
            while let Ok(evt) = rx.recv().await {
                if my_cancel
                    .as_ref()
                    .map(|c| c.load(Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    break;
                }
                match evt {
                    ScanEvent::Batch(batch) => {
                        let objs: Vec<ThunderFileObject> =
                            batch.into_iter().map(ThunderFileObject::new).collect();
                        store.splice(store.n_items(), 0, &objs);
                    }
                    ScanEvent::Done { .. } => {
                        sig(PaneSignal::StateChanged);
                        break;
                    }
                    ScanEvent::Error(e) => {
                        sig(PaneSignal::Toast(e.to_string()));
                        sig(PaneSignal::StateChanged);
                        break;
                    }
                }
            }
        });

        // Query full disk usage asynchronously
        let df_path = path.clone();
        let (df_tx, df_rx) = async_channel::bounded(1);
        self.runtime.spawn(async move {
            let _ = df_tx.send(query_disk_usage(df_path).await.ok()).await;
        });
        let df_cell = self.disk_usage.clone();
        let sig2 = self.on_signal.clone();
        glib::spawn_future_local(async move {
            if let Ok(usage) = df_rx.recv().await {
                df_cell.set(usage);
                sig2(PaneSignal::StateChanged);
            }
        });

        // Start native Linux inotify watcher on local mounts
        if !is_remote {
            let w_cancel = Arc::new(AtomicBool::new(false));
            *self.watch_cancel.borrow_mut() = Some(w_cancel.clone());
            let (w_tx, w_rx) = async_channel::unbounded();
            let w_path = path;
            self.runtime.spawn(async move {
                let _ = watch_directory(w_path, w_cancel, w_tx).await;
            });
            let pane_c = self.clone();
            glib::spawn_future_local(async move {
                while let Ok(evt) = w_rx.recv().await {
                    match evt {
                        WatchEvent::DirectoryChanged(_) => pane_c.reload(),
                        WatchEvent::DirectoryRemoved(_) => pane_c.go_up(),
                    }
                    break;
                }
            });
        }
    }

    fn run_recursive_search(&self, query: String) {
        if let Some(c) = self.scan_cancel.borrow_mut().take() {
            c.store(true, Ordering::Relaxed);
        }
        self.store.remove_all();
        let cancel = Arc::new(AtomicBool::new(false));
        *self.scan_cancel.borrow_mut() = Some(cancel.clone());
        let (tx, rx) = async_channel::unbounded();
        let root = self.current_dir();
        let show_hidden = self.show_hidden.get();

        self.runtime.spawn(async move {
            recursive_search_async(root, query, show_hidden, cancel, tx).await;
        });

        let store = self.store.clone();
        let ml = self.match_lbl.clone();
        let sig = self.on_signal.clone();
        glib::spawn_future_local(async move {
            let mut total = 0usize;
            while let Ok(evt) = rx.recv().await {
                match evt {
                    SearchEvent::Batch(batch) => {
                        total += batch.len();
                        let objs: Vec<ThunderFileObject> =
                            batch.into_iter().map(ThunderFileObject::new).collect();
                        store.splice(store.n_items(), 0, &objs);
                        ml.set_text(&format!("{total} found…"));
                    }
                    SearchEvent::Done { matched, scanned } => {
                        ml.set_text(&format!("{matched} / {scanned} scanned"));
                        sig(PaneSignal::StateChanged);
                        break;
                    }
                }
            }
        });
    }

    fn rebuild_tabs(&self) {
        while let Some(c) = self.tabs_bar.first_child() {
            self.tabs_bar.remove(&c);
        }

        let count = self.tabs.borrow().len();
        let active = self.active_tab.get();

        for i in 0..count {
            let title = self.tabs.borrow()[i].title();
            let pill = GtkBox::new(Orientation::Horizontal, 4);
            pill.add_css_class("thunder-tab-pill");
            if i == active {
                pill.add_css_class("thunder-tab-pill-active");
            }

            let btn = Button::with_label(&title);
            btn.set_has_frame(false);
            {
                let p = self.clone();
                btn.connect_clicked(move |_| {
                    p.active_tab.set(i);
                    p.rebuild_tabs();
                    p.reload();
                });
            }
            pill.append(&btn);

            if count > 1 {
                let close = Button::from_icon_name("window-close-symbolic");
                close.set_has_frame(false);
                let p = self.clone();
                close.connect_clicked(move |_| p.close_tab(i));
                pill.append(&close);
            }

            // Middle-click to close tab
            let mid_click = GestureClick::new();
            mid_click.set_button(2);
            {
                let p = self.clone();
                mid_click.connect_pressed(move |_, _, _, _| p.close_tab(i));
            }
            pill.add_controller(mid_click);

            // Drag-to-reorder tabs
            let drag = DragSource::new();
            drag.set_actions(gdk::DragAction::MOVE);
            drag.connect_prepare(move |_, _, _| {
                let val = glib::Value::from(&(i as u32));
                Some(gdk::ContentProvider::for_value(&val))
            });
            pill.add_controller(drag);

            let drop_t = DropTarget::new(u32::static_type(), gdk::DragAction::MOVE);
            {
                let p = self.clone();
                drop_t.connect_drop(move |_, value, _, _| {
                    let Ok(from_u32) = value.get::<u32>() else {
                        return false;
                    };
                    let from = from_u32 as usize;
                    let to = i;
                    if from == to {
                        return false;
                    }
                    let mut tabs = p.tabs.borrow_mut();
                    if from < tabs.len() && to < tabs.len() {
                        let moved = tabs.remove(from);
                        tabs.insert(to, moved);
                        drop(tabs);
                        p.active_tab.set(to);
                        p.rebuild_tabs();
                        return true;
                    }
                    false
                });
            }
            pill.add_controller(drop_t);

            self.tabs_bar.append(&pill);
        }

        let add_btn = Button::from_icon_name("list-add-symbolic");
        add_btn.set_has_frame(false);
        add_btn.set_tooltip_text(Some("New Tab (Ctrl+T)"));
        {
            let p = self.clone();
            add_btn.connect_clicked(move |_| p.open_new_tab(p.current_dir()));
        }
        self.tabs_bar.append(&add_btn);
    }

    fn show_context_menu(&self, x: i32, y: i32) {
        let selected = self.selected_entries();
        let menu = GtkBox::new(Orientation::Vertical, 2);
        menu.set_margin_start(4);
        menu.set_margin_end(4);
        menu.set_margin_top(4);
        menu.set_margin_bottom(4);

        let pop = self.context_popover.clone();
        let add_item = |label: &str, cb: Box<dyn Fn()>| {
            let b = Button::with_label(label);
            b.set_has_frame(false);
            let lbl = b.child().and_downcast::<Label>();
            if let Some(l) = lbl {
                l.set_xalign(0.0);
            }
            let pop_c = pop.clone();
            b.connect_clicked(move |_| {
                pop_c.popdown();
                cb();
            });
            menu.append(&b);
        };

        if !selected.is_empty() {
            let p = self.clone();
            add_item("Open", Box::new(move || p.activate_selected()));
            if selected.len() == 1 && selected[0].is_dir {
                let p2 = self.clone();
                let dir_path = selected[0].path.clone();
                add_item("Open in New Tab", Box::new(move || p2.open_new_tab(dir_path.clone())));
            }
            let sig = self.on_signal.clone();
            let paths: Vec<PathBuf> = selected.iter().map(|e| e.path.clone()).collect();
            let paths2 = paths.clone();
            add_item(
                "Copy",
                Box::new(move || {
                    sig(PaneSignal::ClipboardSet {
                        paths: paths.clone(),
                        cut: false,
                    })
                }),
            );
            let sig2 = self.on_signal.clone();
            add_item(
                "Cut",
                Box::new(move || {
                    sig2(PaneSignal::ClipboardSet {
                        paths: paths2.clone(),
                        cut: true,
                    })
                }),
            );
        }

        let sig_p = self.on_signal.clone();
        let dest = self.current_dir();
        add_item(
            "Paste Here",
            Box::new(move || sig_p(PaneSignal::ClipboardPaste { dest_dir: dest.clone() })),
        );

        if !selected.is_empty() {
            let p_ren = self.clone();
            let sel_ren = selected.clone();
            add_item(
                "Bulk Rename…",
                Box::new(move || {
                    if let Some(win) = p_ren.widget.root().and_downcast::<gtk4::Window>() {
                        let p_done = p_ren.clone();
                        open_bulk_renamer(&win, sel_ren.clone(), p_ren.runtime.clone(), move || {
                            p_done.reload();
                        });
                    }
                }),
            );

            let rt_tr = self.runtime.clone();
            let targets: Vec<PathBuf> = selected.iter().map(|e| e.path.clone()).collect();
            let targets_del = targets.clone();
            let trash_root = self.xdg.trash_dir.clone();
            add_item(
                "Move to Trash",
                Box::new(move || {
                    rt_tr.ops.submit(FileOpKind::Trash {
                        targets: targets.clone(),
                        trash_root: trash_root.clone(),
                    });
                }),
            );

            let rt_del = self.runtime.clone();
            add_item(
                "Delete Permanently",
                Box::new(move || {
                    rt_del.ops.submit(FileOpKind::Delete {
                        targets: targets_del.clone(),
                    });
                }),
            );
        }

        if selected.len() == 1 {
            if !selected[0].is_dir {
                let p_ow = self.clone();
                let ent_ow = selected[0].clone();
                add_item(
                    "Open With…",
                    Box::new(move || {
                        if let Some(win) = p_ow.widget.root().and_downcast::<gtk4::Window>() {
                            let sig = p_ow.on_signal.clone();
                            open_with_dialog(&win, ent_ow.clone(), p_ow.runtime.clone(), move |msg| {
                                sig(PaneSignal::Toast(msg));
                            });
                        }
                    }),
                );
            }
            let p_prop = self.clone();
            let ent = selected[0].clone();
            add_item(
                "Properties…",
                Box::new(move || {
                    if let Some(win) = p_prop.widget.root().and_downcast::<gtk4::Window>() {
                        open_properties_dialog(&win, ent.clone(), p_prop.runtime.clone());
                    }
                }),
            );
        }

        // Trash management quick actions when browsing Trash
        let trash_files = self.xdg.trash_dir.join("files");
        if self.current_dir() == trash_files {
            menu.append(&gtk4::Separator::new(Orientation::Horizontal));
            if !selected.is_empty() {
                let rt_r = self.runtime.clone();
                let tr_root = self.xdg.trash_dir.clone();
                let names: Vec<String> = selected.iter().map(|e| e.name.clone()).collect();
                let sig_r = self.on_signal.clone();
                let pane_r = self.clone();
                add_item(
                    "Restore from Trash",
                    Box::new(move || {
                        let root = tr_root.clone();
                        let list = names.clone();
                        let (tx, rx) = async_channel::bounded(1);
                        rt_r.spawn(async move {
                            let mut ok_n = 0usize;
                            for n in list {
                                if crate::fs::trash::restore_from_trash(&root, &n).await.is_ok() {
                                    ok_n += 1;
                                }
                            }
                            let _ = tx.send(ok_n).await;
                        });
                        let sig_ui = sig_r.clone();
                        let pane_ui = pane_r.clone();
                        glib::spawn_future_local(async move {
                            if let Ok(n) = rx.recv().await {
                                sig_ui(PaneSignal::Toast(format!("Restored {n} item(s)")));
                                pane_ui.reload();
                            }
                        });
                    }),
                );
            }
            let rt_e = self.runtime.clone();
            let tr_root_e = self.xdg.trash_dir.clone();
            let sig_e = self.on_signal.clone();
            let pane_e = self.clone();
            add_item(
                "Empty Trash",
                Box::new(move || {
                    let root = tr_root_e.clone();
                    let (tx, rx) = async_channel::bounded(1);
                    rt_e.spawn(async move {
                        let _ = tx.send(crate::fs::trash::empty_trash(&root).await).await;
                    });
                    let sig_ui = sig_e.clone();
                    let pane_ui = pane_e.clone();
                    glib::spawn_future_local(async move {
                        if let Ok(Ok(n)) = rx.recv().await {
                            sig_ui(PaneSignal::Toast(format!("Emptied {n} item(s) from Trash")));
                            pane_ui.reload();
                        }
                    });
                }),
            );
        }

        let folder_targets: Vec<PathBuf> = {
            let dirs: Vec<PathBuf> = selected
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| e.path.clone())
                .collect();
            if !dirs.is_empty() {
                dirs
            } else if selected.is_empty() {
                vec![self.current_dir()]
            } else {
                Vec::new()
            }
        };
        if !folder_targets.is_empty() {
            menu.append(&gtk4::Separator::new(Orientation::Horizontal));
            let col_title = if selected.is_empty() {
                "CURRENT FOLDER COLOR"
            } else {
                "FOLDER COLOR"
            };
            let col_lbl = Label::new(Some(col_title));
            col_lbl.set_xalign(0.0);
            col_lbl.add_css_class("thunder-popover-section");
            col_lbl.set_margin_start(6);
            menu.append(&col_lbl);

            let swatch_row = GtkBox::new(Orientation::Horizontal, 4);
            swatch_row.set_margin_start(6);
            swatch_row.set_margin_end(6);
            swatch_row.set_margin_bottom(4);
            let current_tag = if folder_targets.len() == 1 {
                self.folder_colors.get(&folder_targets[0])
            } else {
                None
            };
            for sw in FOLDER_SWATCHES {
                let is_active = current_tag.as_deref() == Some(sw.id);
                let b = make_swatch_button(sw.id, sw.label, sw.tab_rgb, is_active, &self.icon_cache);
                let fc = self.folder_colors.clone();
                let rt = self.runtime.clone();
                let targets = folder_targets.clone();
                let pop_c = self.context_popover.clone();
                let sig_c = self.on_signal.clone();
                let sw_id = sw.id;
                b.connect_clicked(move |_| {
                    fc.set_many(&targets, Some(sw_id), &rt);
                    pop_c.popdown();
                    sig_c(PaneSignal::FolderColorsChanged);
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
                let targets = folder_targets;
                let pop_c = self.context_popover.clone();
                let sig_c = self.on_signal.clone();
                reset_b.connect_clicked(move |_| {
                    fc.set_many(&targets, None, &rt);
                    pop_c.popdown();
                    sig_c(PaneSignal::FolderColorsChanged);
                });
            }
            swatch_row.append(&reset_b);
            menu.append(&swatch_row);
        }

        // Dynamic Custom Actions matching current selection
        let matching: Vec<CustomAction> = self
            .actions
            .borrow()
            .iter()
            .filter(|a| a.matches_selection(&selected))
            .cloned()
            .collect();
        if !matching.is_empty() {
            menu.append(&gtk4::Separator::new(Orientation::Horizontal));
            for act in matching {
                let rt = self.runtime.clone();
                let dir = self.current_dir();
                let sel_c = selected.clone();
                let act_c = act.clone();
                let sig = self.on_signal.clone();
                add_item(
                    &act.name,
                    Box::new(move || {
                        let a = act_c.clone();
                        let d = dir.clone();
                        let s = sel_c.clone();
                        let sig_c = sig.clone();
                        let (tx, rx) = async_channel::bounded(1);
                        rt.spawn(async move {
                            let _ = tx.send(spawn_action(&a, &d, &s).await).await;
                        });
                        glib::spawn_future_local(async move {
                            if let Ok(Err(e)) = rx.recv().await {
                                sig_c(PaneSignal::Toast(format!("Action error: {e}")));
                            }
                        });
                    }),
                );
            }
        }

        self.context_popover.set_child(Some(&menu));
        self.context_popover
            .set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
        self.context_popover.popup();
    }
}

fn request_thumbnail_async(
    fo: ThunderFileObject,
    entry: FileEntry,
    icon: Image,
    runtime: &RuntimeHub,
) {
    if !entry.supports_thumbnail() || entry.kind == FileKind::BrokenSymlink {
        return;
    }
    if runtime.mounts.is_remote_path(&entry.path) {
        return;
    }
    if !fo.mark_thumb_requested() {
        return;
    }
    let path = entry.path;
    let thumbs = runtime.thumbs.clone();
    let (tx, rx) = async_channel::bounded(1);
    runtime.spawn(async move {
        if let Ok(img) = thumbs.request(path).await {
            let _ = tx.send(img).await;
        }
    });
    glib::spawn_future_local(async move {
        if let Ok(img) = rx.recv().await {
            let bytes = glib::Bytes::from_owned(img.rgba);
            let stride = (img.width * 4) as usize;
            let tex = gdk::MemoryTexture::new(
                img.width as i32,
                img.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                stride,
            );
            fo.set_thumbnail(tex.clone());
            icon.set_paintable(Some(&tex));
        }
    });
}
