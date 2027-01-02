// src/ui/pane.rs — One side of the window: tabs, path bar, filter, and the files themselves
use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{
    gdk, gio, glib, Align, Box as GtkBox, Button, ColumnView, ColumnViewColumn, CustomFilter, CustomSorter, DragSource,
    EventControllerFocus, EventControllerScroll, FilterChange, FilterListModel, GestureClick, GridView, Image, Label,
    ListScrollFlags, MultiSelection, Orientation, Overlay, ScrolledWindow, SearchEntry, SortListModel, SorterChange,
    ToggleButton,
};

use crate::error::ThunderError;
use crate::fs::archive::{detect_archive_format, list_archive_dir};
use crate::fs::ops::count_items;
use crate::fs::scanner::{expand_tilde, read_entry, scan_directory_batched, ScanEvent};
use crate::fs::search::{fuzzy_score, recursive_search_async, SearchEvent};
use crate::fs::util::display_name;
use crate::fs::watcher::{watch_directory, WatchEvent};
use crate::fs::{compare_entries, trash, FileEntry, SortColumn, SortOrder};
use crate::ui::cells::{cell_at, drag_picture, factory, first_cell, CellKind, Column, FileCell};
use crate::ui::clipboard::files_provider;
use crate::ui::context::{AppContext, AppEvent};
use crate::ui::dnd::{self, Dest};
use crate::ui::file_object::{ChildCount, Origin, ThunderFileObject};
use crate::ui::location::Location;
use crate::ui::pathbar::{PathBar, PathBarAction};

const LIST_SIZES: [i32; 7] = [16, 20, 24, 32, 40, 48, 64];
const GRID_SIZES: [i32; 8] = [48, 64, 80, 96, 128, 160, 192, 256];
const EMPTY: &str = "This folder is empty";
const MAX_HISTORY: usize = 100;
/// Dropping a list this long frees enough memory to be worth handing back.
const TRIM_AFTER: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    List,
    Grid,
    Compact,
}

impl ViewMode {
    pub fn id(self) -> &'static str {
        match self {
            ViewMode::List => "list",
            ViewMode::Grid => "grid",
            ViewMode::Compact => "compact",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id.to_ascii_lowercase().as_str() {
            "grid" | "icons" => ViewMode::Grid,
            "compact" => ViewMode::Compact,
            _ => ViewMode::List,
        }
    }
}

/// `None` sorts by name.
pub type Sort = (Option<Column>, SortOrder);

/// A tab on its way to another place in the bar. The type exists only in this program, so
/// other programs don't accept it.
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "ThunderDraggedTab")]
struct DraggedTab {
    pane: usize,
    tab: usize,
}

/// What a new pane starts with.
#[derive(Clone)]
pub struct PaneSetup {
    pub tabs: Vec<Location>,
    pub active: usize,
    pub view: ViewMode,
    pub sort: Sort,
    pub show_hidden: bool,
    pub icon_list: i32,
    pub icon_grid: i32,
    pub hidden_columns: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum PaneEvent {
    /// The pane got the keyboard focus or was clicked.
    Activated,
    /// Another location or tab is shown.
    Location,
    /// The items or the selection changed.
    Contents,
    /// Folders appeared in the folder shown, or went away.
    Folders,
    /// View, sorting or columns changed.
    View,
    /// Items were double-clicked, or Enter was pressed on them.
    Open(Vec<Rc<FileEntry>>),
    /// The middle mouse button was pressed on a folder.
    OpenInTab(Location),
    /// A context menu is wanted at this point of `FilePane::menu_parent`.
    Menu { x: f64, y: f64 },
    Command(String),
    /// An address such as sftp:// was entered.
    Address(String),
    Zoom(i32),
}

#[derive(Debug, Clone)]
struct Visit {
    location: Location,
    /// The item that had the focus when the location was left.
    cursor: Option<PathBuf>,
}

struct Tab {
    here: Visit,
    back: Vec<Visit>,
    forward: Vec<Visit>,
}

impl Tab {
    fn new(location: Location) -> Self {
        Self { here: Visit { location, cursor: None }, back: Vec::new(), forward: Vec::new() }
    }
}

pub struct PaneInner {
    ctx: AppContext,
    pub widget: GtkBox,
    pathbar: OnceCell<PathBar>,
    /// How many items there are, beside the name of the folder.
    path_sum: Label,
    tabbar: ScrolledWindow,
    tab_box: GtkBox,
    filter_bar: GtkBox,
    filter_entry: SearchEntry,
    subfolders: ToggleButton,
    banner: GtkBox,
    banner_label: Label,
    banner_buttons: GtkBox,
    overlay: Overlay,
    scroll: ScrolledWindow,
    message: GtkBox,
    /// Has the keyboard focus while there are no files that could have it.
    rest: GtkBox,
    message_icon: Image,
    message_label: Label,
    column_view: ColumnView,
    name_column: ColumnViewColumn,
    columns: Vec<(Column, ColumnViewColumn)>,
    column_actions: gio::SimpleActionGroup,
    grid_view: GridView,

    store: gio::ListStore,
    filter: CustomFilter,
    filter_text: Rc<RefCell<String>>,
    sorter: CustomSorter,
    sort: Rc<Cell<Sort>>,
    selection: MultiSelection,
    by_path: RefCell<HashMap<PathBuf, ThunderFileObject>>,
    /// Size of the largest file, which the bars in the size column are measured by.
    largest: Rc<Cell<u64>>,

    tabs: RefCell<Vec<Tab>>,
    active: Cell<usize>,
    closed: RefCell<Vec<Location>>,
    view: Cell<ViewMode>,
    show_hidden: Cell<bool>,
    icon_list: Cell<i32>,
    icon_grid: Cell<i32>,

    /// Goes up with every load, so that late results of an earlier one can be told apart.
    generation: Cell<u64>,
    cancel: RefCell<Arc<AtomicBool>>,
    loading: Cell<bool>,
    problem: RefCell<Option<String>>,
    pending_select: RefCell<Vec<PathBuf>>,
    contents_queued: Cell<bool>,
    typed: RefCell<(String, Option<Instant>)>,
    search_timer: RefCell<Option<glib::SourceId>>,
    drop_cell: RefCell<Option<FileCell>>,
    on_event: Box<dyn Fn(PaneEvent)>,
}

#[derive(Clone, glib::Downgrade)]
pub struct FilePane(Rc<PaneInner>);

impl std::ops::Deref for FilePane {
    type Target = PaneInner;
    fn deref(&self) -> &PaneInner {
        &self.0
    }
}

impl PartialEq for FilePane {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

type Item = (FileEntry, Option<Origin>);

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

impl FilePane {
    pub fn new(ctx: &AppContext, setup: PaneSetup, on_event: impl Fn(PaneEvent) + 'static) -> Self {
        let store = gio::ListStore::new::<ThunderFileObject>();
        let filter_text = Rc::new(RefCell::new(String::new()));
        let filter = CustomFilter::new({
            let text = filter_text.clone();
            move |obj| {
                let text = text.borrow();
                text.is_empty()
                    || obj
                        .downcast_ref::<ThunderFileObject>()
                        .is_some_and(|o| o.with_entry(|e| fuzzy_score(&text, &e.name).is_some()))
            }
        });
        let sort: Rc<Cell<Sort>> = Rc::new(Cell::new((None, SortOrder::Ascending)));
        let sorter = CustomSorter::new({
            let sort = sort.clone();
            let folders_first = ctx.cfg.folders_first;
            move |a, b| match (a.downcast_ref::<ThunderFileObject>(), b.downcast_ref::<ThunderFileObject>()) {
                (Some(a), Some(b)) => compare_objects(a, b, sort.get(), folders_first).into(),
                _ => gtk4::Ordering::Equal,
            }
        });
        let filter_model = FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let sort_model = SortListModel::new(Some(filter_model), Some(sorter.clone()));
        let selection = MultiSelection::new(Some(sort_model));

        let widget = GtkBox::new(Orientation::Vertical, 0);
        widget.add_css_class("thunder-pane");
        widget.set_hexpand(true);
        widget.set_vexpand(true);

        // Tabs
        let tab_box = GtkBox::new(Orientation::Horizontal, 0);
        let tabbar = ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::External)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .child(&tab_box)
            .build();
        tabbar.add_css_class("thunder-tabbar");

        // Filter
        let filter_entry = SearchEntry::builder().hexpand(true).placeholder_text("Filter by name").build();
        let subfolders = ToggleButton::with_label("Subfolders");
        subfolders.set_tooltip_text(Some(&ctx.keys.tooltip("Search in all subfolders", "search")));
        let filter_close = Button::from_icon_name("window-close-symbolic");
        filter_close.set_has_frame(false);
        filter_close.set_tooltip_text(Some("Close (Esc)"));
        let filter_bar = GtkBox::new(Orientation::Horizontal, 6);
        filter_bar.add_css_class("thunder-filter-bar");
        filter_bar.append(&filter_entry);
        filter_bar.append(&subfolders);
        filter_bar.append(&filter_close);
        filter_bar.set_visible(false);

        // Notice above the files, for archives and the trash
        let banner = GtkBox::new(Orientation::Horizontal, 8);
        banner.add_css_class("thunder-notice");
        let banner_label = Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk4::pango::EllipsizeMode::Middle).build();
        let banner_buttons = GtkBox::new(Orientation::Horizontal, 6);
        banner.append(&banner_label);
        banner.append(&banner_buttons);
        banner.set_visible(false);

        // Files
        let column_view = ColumnView::new(None::<MultiSelection>);
        column_view.set_enable_rubberband(true);
        column_view.set_reorderable(false);
        column_view.set_single_click_activate(ctx.cfg.single_click);
        // Column headers only choose the order; the list is sorted by `sorter`.
        let any_order = || CustomSorter::new(|_, _| gtk4::Ordering::Equal);
        let name_column = ColumnViewColumn::builder().title("Name").expand(true).fixed_width(160).resizable(true).sorter(&any_order()).build();
        column_view.append_column(&name_column);
        let columns: Vec<_> = Column::ALL
            .into_iter()
            .map(|c| {
                let col = ColumnViewColumn::builder().title(c.title()).resizable(true).fixed_width(c.width()).build();
                if c != Column::Permissions {
                    col.set_sorter(Some(&any_order()));
                }
                column_view.append_column(&col);
                (c, col)
            })
            .collect();
        let grid_view = GridView::new(None::<MultiSelection>, None::<gtk4::ListItemFactory>);
        grid_view.set_enable_rubberband(true);
        grid_view.set_single_click_activate(ctx.cfg.single_click);
        let scroll = ScrolledWindow::builder().vexpand(true).hexpand(true).build();

        let message = GtkBox::new(Orientation::Vertical, 10);
        message.set_halign(Align::Center);
        message.set_valign(Align::Center);
        message.set_can_target(false);
        message.add_css_class("thunder-empty");
        let message_icon = Image::builder().pixel_size(56).build();
        let message_label =
            Label::builder().wrap(true).max_width_chars(48).justify(gtk4::Justification::Center).build();
        message.append(&message_icon);
        message.append(&message_label);
        message.set_visible(false);
        let overlay = Overlay::builder().child(&scroll).vexpand(true).css_classes(["thunder-files"]).build();
        overlay.add_overlay(&message);
        let rest = GtkBox::builder().focusable(true).can_target(false).visible(false).build();
        rest.set_halign(Align::Start);
        rest.set_valign(Align::Start);
        overlay.add_overlay(&rest);

        let mut tabs: Vec<Tab> = setup.tabs.into_iter().map(Tab::new).collect();
        if tabs.is_empty() {
            tabs.push(Tab::new(Location::Dir(dirs::home_dir().unwrap_or_else(|| "/".into()))));
        }
        let active = setup.active.min(tabs.len() - 1);
        let first = tabs[active].here.location.clone();

        let pane = Self(Rc::new(PaneInner {
            ctx: ctx.clone(),
            widget,
            pathbar: OnceCell::new(),
            path_sum: Label::builder().css_classes(["thunder-path-sum"]).build(),
            tabbar,
            tab_box,
            filter_bar,
            filter_entry,
            subfolders,
            banner,
            banner_label,
            banner_buttons,
            overlay,
            scroll,
            message,
            rest,
            message_icon,
            message_label,
            column_view,
            name_column,
            columns,
            column_actions: gio::SimpleActionGroup::new(),
            grid_view,
            store,
            filter,
            filter_text,
            sorter,
            sort,
            selection,
            by_path: RefCell::default(),
            largest: Rc::default(),
            tabs: RefCell::new(tabs),
            active: Cell::new(active),
            closed: RefCell::default(),
            view: Cell::new(setup.view),
            show_hidden: Cell::new(setup.show_hidden),
            icon_list: Cell::new(setup.icon_list),
            icon_grid: Cell::new(setup.icon_grid),
            generation: Cell::new(0),
            cancel: RefCell::default(),
            loading: Cell::new(false),
            problem: RefCell::default(),
            pending_select: RefCell::default(),
            contents_queued: Cell::new(false),
            typed: RefCell::default(),
            search_timer: RefCell::default(),
            drop_cell: RefCell::default(),
            on_event: Box::new(on_event),
        }));

        let pathbar = PathBar::new(
            ctx,
            first,
            glib::clone!(
                #[weak]
                pane,
                move |action| match action {
                    PathBarAction::Go(l) => pane.open(l),
                    PathBarAction::Typed(text) => pane.go(&text),
                    PathBarAction::Command(c) => pane.emit(PaneEvent::Command(c)),
                    PathBarAction::Leave => pane.focus_files(),
                }
            ),
        );
        let path_row = GtkBox::new(Orientation::Horizontal, 10);
        path_row.add_css_class("thunder-path-row");
        path_row.append(&pathbar.widget);
        path_row.append(&pane.path_sum);
        let _ = pane.pathbar.set(pathbar);
        for w in [pane.tabbar.upcast_ref::<gtk4::Widget>(), path_row.upcast_ref(), pane.filter_bar.upcast_ref()] {
            pane.widget.append(w);
        }
        pane.widget.append(&pane.banner);
        pane.widget.append(&pane.overlay);

        pane.connect_models();
        pane.connect_columns(&setup.hidden_columns);
        pane.connect_pointer();
        pane.connect_filter(&filter_close);
        pane.set_sort(setup.sort);
        pane.rebuild_factories();
        pane.apply_view();
        pane
    }

    fn emit(&self, evt: PaneEvent) {
        (self.on_event)(evt);
    }

    fn connect_models(&self) {
        self.selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, _, _| pane.contents_changed()
        ));
        self.selection.connect_items_changed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, _, _, _| pane.contents_changed()
        ));
        self.column_view.connect_activate(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, pos| pane.activate(pos)
        ));
        self.grid_view.connect_activate(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, pos| pane.activate(pos)
        ));
        self.scroll.hadjustment().connect_changed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            // Later: the new width is reported in the middle of laying the window out.
            move |_| {
                glib::idle_add_local_once(move || pane.fit_grid_columns());
            }
        ));
        if let Some(sorter) = self.column_view.sorter().and_downcast::<gtk4::ColumnViewSorter>() {
            sorter.connect_changed(glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move |s, _| {
                    let Some(by) = s.primary_sort_column() else { return };
                    let order = match s.primary_sort_order() {
                        gtk4::SortType::Descending => SortOrder::Descending,
                        _ => SortOrder::Ascending,
                    };
                    let column = pane.columns.iter().find(|(_, c)| *c == by).map(|(id, _)| *id);
                    if pane.sort.replace((column, order)) != (column, order) {
                        pane.sorter.changed(SorterChange::Different);
                        pane.emit(PaneEvent::View);
                    }
                }
            ));
        }
    }

    fn connect_columns(&self, hidden: &[String]) {
        let menu = gio::Menu::new();
        for (id, _) in &self.columns {
            if matches!(id, Column::Location | Column::Deleted) {
                continue;
            }
            let shown = !hidden.iter().any(|h| h == id.id());
            let action = gio::SimpleAction::new_stateful(id.id(), None, &shown.to_variant());
            action.connect_change_state(glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move |a, state| if let Some(s) = state {
                    a.set_state(s);
                    pane.apply_columns();
                    pane.emit(PaneEvent::View);
                }
            ));
            self.column_actions.add_action(&action);
            menu.append(Some(id.title()), Some(&format!("columns.{}", id.id())));
        }
        self.column_view.insert_action_group("columns", Some(&self.column_actions));
        self.name_column.set_header_menu(Some(&menu));
        for (_, col) in &self.columns {
            col.set_header_menu(Some(&menu));
        }
    }

    fn column_shown(&self, column: Column) -> bool {
        self.column_actions.action_state(column.id()).and_then(|s| s.get::<bool>()).unwrap_or(true)
    }

    fn apply_columns(&self) {
        let trash = self.location() == Location::Trash;
        for (id, col) in &self.columns {
            col.set_visible(match id {
                Column::Location => trash || self.is_searching(),
                Column::Deleted => trash,
                other => self.column_shown(*other),
            });
        }
    }

    pub fn hidden_columns(&self) -> Vec<String> {
        let own = self.columns.iter().filter(|(c, _)| !matches!(c, Column::Location | Column::Deleted));
        own.filter(|(c, _)| !self.column_shown(*c)).map(|(c, _)| c.id().to_string()).collect()
    }

    fn connect_pointer(&self) {
        let focus = EventControllerFocus::new();
        focus.connect_enter(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| pane.emit(PaneEvent::Activated)
        ));
        self.widget.add_controller(focus);

        let any = GestureClick::builder().button(0).propagation_phase(gtk4::PropagationPhase::Capture).build();
        any.connect_pressed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, _, _, _| pane.emit(PaneEvent::Activated)
        ));
        self.widget.add_controller(any);

        let menu = GestureClick::builder().button(3).propagation_phase(gtk4::PropagationPhase::Capture).build();
        menu.connect_pressed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |g, _, x, y| {
                let over = pane.overlay.pick(x, y, gtk4::PickFlags::DEFAULT);
                if over.is_some_and(|w| in_header(&w)) {
                    return;
                }
                g.set_state(gtk4::EventSequenceState::Claimed);
                match pane.cell_at(x, y) {
                    Some(cell) if cell.is_selected() => {}
                    Some(cell) => {
                        if let Some(pos) = cell.position() {
                            pane.selection.select_item(pos, true);
                        }
                    }
                    None => {
                        pane.selection.unselect_all();
                    }
                }
                pane.focus_files();
                pane.emit(PaneEvent::Menu { x, y });
            }
        ));
        self.overlay.add_controller(menu);

        let middle = GestureClick::builder().button(2).build();
        middle.connect_pressed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, _, x, y| {
                let Some(entry) = pane.cell_at(x, y).and_then(|c| c.item()).map(|o| o.entry()) else { return };
                if let Some(l) = pane.location_of(&entry) {
                    pane.emit(PaneEvent::OpenInTab(l));
                }
            }
        ));
        self.overlay.add_controller(middle);

        // A click on empty space clears the selection.
        let empty = GestureClick::new();
        empty.connect_released(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |g, _, x, y| {
                let mods = g.current_event_state();
                let extend = mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK);
                let over = pane.overlay.pick(x, y, gtk4::PickFlags::DEFAULT);
                let on_files = over.is_some_and(|w| {
                    !in_header(&w) && (w.is_ancestor(&pane.scroll) || w == *pane.scroll.upcast_ref::<gtk4::Widget>())
                        && w.ancestor(gtk4::Scrollbar::static_type()).is_none()
                });
                if on_files && !extend && pane.cell_at(x, y).is_none() {
                    pane.selection.unselect_all();
                    pane.focus_files();
                }
            }
        ));
        self.overlay.add_controller(empty);

        let wheel = EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL | gtk4::EventControllerScrollFlags::DISCRETE);
        wheel.set_propagation_phase(gtk4::PropagationPhase::Capture);
        wheel.connect_scroll(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |c, _, dy| {
                if !c.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) || dy == 0.0 {
                    return glib::Propagation::Proceed;
                }
                pane.emit(PaneEvent::Zoom(if dy < 0.0 { 1 } else { -1 }));
                glib::Propagation::Stop
            }
        ));
        self.overlay.add_controller(wheel);

        // GTK puts the selection rectangle under the pointer as soon as the button is pressed, and
        // from then on it hides the item from the drag below. Dragging an icon or a name moves
        // files, so there is no rectangle for those.
        let press = GestureClick::builder().button(1).propagation_phase(gtk4::PropagationPhase::Capture).build();
        press.connect_pressed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, _, x, y| {
                let select = !pane.on_item(x, y);
                pane.column_view.set_enable_rubberband(select);
                pane.grid_view.set_enable_rubberband(select);
            }
        ));
        self.overlay.add_controller(press);

        // Drag files out
        let picture = Rc::new(RefCell::new(None));
        let drag = DragSource::new();
        drag.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE | gdk::DragAction::LINK);
        // The pointer has to be on an icon or a name; elsewhere, dragging selects.
        drag.set_propagation_phase(gtk4::PropagationPhase::Capture);
        drag.connect_prepare(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            #[strong]
            picture,
            #[upgrade_or_default]
            move |d, x, y| {
                let cell = pane.cell_at(x, y).filter(|_| pane.on_item(x, y))?;
                if matches!(pane.location(), Location::Archive { .. }) {
                    return None;
                }
                if !cell.is_selected() {
                    pane.selection.select_item(cell.position()?, true);
                }
                if let Some(icon) = drag_picture(&cell) {
                    d.set_icon(Some(&icon), 8, 8);
                    picture.replace(Some(icon));
                }
                Some(files_provider(&pane.selected_paths()))
            }
        ));
        drag.connect_drag_begin(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_, drag| {
                let n = pane.selection.selection().size();
                if let Some(icon) = picture.take() {
                    dnd::show_dragged(drag, &icon, n);
                }
            }
        ));
        self.overlay.add_controller(drag);

        // Drop files in
        let drop = dnd::drop_target(
            &self.ctx,
            glib::clone!(
                #[weak(rename_to = pane)]
                self,
                #[upgrade_or_default]
                move |_, x, y| pane.drop_dest(x, y)
            ),
        );
        drop.connect_leave(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| pane.mark_drop_cell(None)
        ));
        self.overlay.add_controller(drop);
    }

    /// The file at a point of the area that shows the files.
    fn cell_at(&self, x: f64, y: f64) -> Option<FileCell> {
        let view = self.view_widget();
        let p = self.overlay.compute_point(&view, &gtk4::graphene::Point::new(x as f32, y as f32))?;
        cell_at(&view, p.x() as f64, p.y() as f64)
    }

    /// Whether the point is on an item's icon or name, and not only in its row.
    /// For selected items, the space after the name counts too.
    fn on_item(&self, x: f64, y: f64) -> bool {
        let Some(mut w) = self.overlay.pick(x, y, gtk4::PickFlags::DEFAULT) else { return false };
        loop {
            if let Some(c) = w.downcast_ref::<FileCell>() {
                let at = self.overlay.compute_point(c, &gtk4::graphene::Point::new(x as f32, y as f32));
                return c.has_icon() && (c.is_selected() || at.is_some_and(|p| c.is_picture_or_name(p.x())));
            }
            match w.parent() {
                Some(p) => w = p,
                None => return false,
            }
        }
    }

    fn drop_dest(&self, x: f64, y: f64) -> Option<Dest> {
        let cell = self.cell_at(x, y);
        let into = cell.as_ref().and_then(|c| c.item()).map(|o| o.entry()).filter(|e| e.is_dir);
        let location = self.location();
        let dest = match (&location, into) {
            (Location::Archive { .. }, _) => None,
            (Location::Trash, _) => Some((Dest::Trash, None)),
            (Location::Dir(_), Some(e)) => Some((Dest::Folder(e.path.clone()), cell)),
            (Location::Dir(d), None) => Some((Dest::Folder(d.clone()), None)),
        };
        let (dest, cell) = dest.map_or((None, None), |(d, c)| (Some(d), c));
        self.mark_drop_cell(cell);
        dest
    }

    fn mark_drop_cell(&self, cell: Option<FileCell>) {
        if cell.is_some() {
            self.overlay.add_css_class("thunder-drop-inside");
        } else {
            self.overlay.remove_css_class("thunder-drop-inside");
        }
        if let Some(c) = &cell {
            c.add_css_class("thunder-drop");
        }
        let old = self.drop_cell.replace(cell.clone());
        if let Some(o) = old.filter(|o| Some(o) != cell.as_ref()) {
            o.remove_css_class("thunder-drop");
        }
    }

    fn connect_filter(&self, close: &Button) {
        self.filter_entry.connect_changed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| pane.filter_changed(true)
        ));
        self.subfolders.connect_toggled(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| {
                pane.filter_changed(false);
                pane.filter_entry.grab_focus();
            }
        ));
        close.connect_clicked(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| pane.close_filter()
        ));
        self.filter_entry.connect_stop_search(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| pane.close_filter()
        ));
        self.filter_entry.connect_activate(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move |_| pane.leave_filter_entry()
        ));
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, _| {
                if key != gdk::Key::Down {
                    return glib::Propagation::Proceed;
                }
                pane.leave_filter_entry();
                glib::Propagation::Stop
            }
        ));
        self.filter_entry.add_controller(keys);
    }

    fn leave_filter_entry(&self) {
        if self.selection.n_items() > 0 && self.selection.selection().is_empty() {
            self.select_position(0);
        } else {
            self.focus_files();
        }
    }
}

fn in_header(w: &gtk4::Widget) -> bool {
    let mut w = Some(w.clone());
    while let Some(x) = w {
        if x.css_name() == "header" {
            return true;
        }
        w = x.parent();
    }
    false
}

/// Compares two items the way they are listed.
fn compare_items<'a>(
    a: (&FileEntry, Option<&'a Origin>),
    b: (&FileEntry, Option<&'a Origin>),
    (column, order): Sort,
    folders_first: bool,
) -> Ordering {
    let by = match column {
        None | Some(Column::Permissions) => SortColumn::Name,
        Some(Column::Size) => SortColumn::Size,
        Some(Column::Type) => SortColumn::Kind,
        Some(Column::Modified) => SortColumn::Modified,
        Some(c @ (Column::Location | Column::Deleted)) => {
            let text = |o: Option<&'a Origin>| o.map(|o| if c == Column::Location { o.location.as_str() } else { o.deleted.as_str() });
            let ord = text(a.1).cmp(&text(b.1));
            let ord = if order == SortOrder::Descending { ord.reverse() } else { ord };
            return ord.then_with(|| compare_items(a, b, (None, SortOrder::Ascending), folders_first));
        }
    };
    compare_entries(a.0, b.0, by, order, folders_first)
}

fn compare_objects(a: &ThunderFileObject, b: &ThunderFileObject, sort: Sort, folders_first: bool) -> Ordering {
    a.with_item(|x, ox| b.with_item(|y, oy| compare_items((x, ox), (y, oy), sort, folders_first)))
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Where the items of a listing come from, reported piece by piece.
enum Loaded {
    Items(Vec<Item>),
    Done,
    Failed(String),
}

impl FilePane {
    /// Stops the current listing and gives the number and the stop flag of a new one.
    fn begin(&self) -> (u64, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel.replace(flag.clone()).store(true, Atomic::Relaxed);
        self.generation.set(self.generation.get() + 1);
        (self.generation.get(), flag)
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.get() == generation
    }

    /// Stops all background work, for a pane that is hidden or closed.
    pub fn suspend(&self) {
        self.begin();
        self.clear();
        self.loading.set(false);
    }

    fn clear(&self) {
        if self.has_focus() {
            self.rest_focus();
        }
        let n = self.store.n_items();
        self.store.remove_all();
        self.by_path.borrow_mut().clear();
        self.largest.set(0);
        self.release_memory(n as usize);
    }

    /// Gives memory back to the system after a long list was dropped. Otherwise the allocator keeps
    /// it, and the program stays as large as its largest folder made it.
    fn release_memory(&self, dropped: usize) {
        thread_local!(static QUEUED: Cell<bool> = const { Cell::new(false) });
        if dropped < TRIM_AFTER || QUEUED.replace(true) {
            return;
        }
        let runtime = self.ctx.runtime.clone();
        // Once the views have let go of the items too.
        glib::timeout_add_local_once(Duration::from_secs(1), move || {
            QUEUED.set(false);
            // SAFETY: only hands unused memory back; it is safe to call from any thread.
            #[cfg(target_env = "gnu")]
            runtime.spawn_blocking(|| unsafe { libc::malloc_trim(0) });
        });
    }

    /// Lists the location from the beginning.
    pub fn load(&self) {
        self.run_load(false);
    }

    /// Lists the location again and applies only the differences, which keeps the selection and
    /// the scroll position.
    pub fn refresh(&self) {
        self.run_load(!self.loading.get() && self.problem.borrow().is_none());
    }

    fn run_load(&self, refresh: bool) {
        let (generation, cancel) = self.begin();
        if !refresh {
            self.clear();
        }
        self.problem.replace(None);
        self.loading.set(true);
        self.apply_columns();
        self.update_banner();
        self.message.set_visible(false);
        glib::timeout_add_local_once(
            Duration::from_millis(400),
            glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move || pane.update_message()
            ),
        );

        let location = self.location();
        let (tx, rx) = async_channel::unbounded();
        self.start_source(&location, cancel.clone(), tx);
        let pane = self.clone();
        glib::spawn_future_local(async move {
            let mut waiting: Vec<Item> = Vec::new();
            let mut flushed = Instant::now();
            while let Ok(evt) = rx.recv().await {
                if !pane.is_current(generation) {
                    return;
                }
                match evt {
                    Loaded::Items(mut items) => {
                        waiting.append(&mut items);
                        // Showing the first few names early is good, but redrawing for each batch
                        // is not.
                        if !refresh && flushed.elapsed() > Duration::from_millis(100) {
                            let items = pane.sorted(std::mem::take(&mut waiting)).await;
                            if !pane.is_current(generation) {
                                return;
                            }
                            pane.add_items(items);
                            flushed = Instant::now();
                        }
                    }
                    Loaded::Failed(problem) => {
                        pane.problem.replace(Some(problem));
                        if refresh {
                            pane.clear();
                        }
                        break;
                    }
                    Loaded::Done => {
                        if refresh {
                            pane.replace_items(std::mem::take(&mut waiting));
                        }
                        break;
                    }
                }
            }
            let waiting = pane.sorted(waiting).await;
            if !pane.is_current(generation) {
                return;
            }
            pane.add_items(waiting);
            pane.loading.set(false);
            pane.update_message();
            pane.contents_changed();
            pane.pending_select.borrow_mut().clear();
        });

        if let (Location::Dir(dir), false) = (location, self.is_searching()) {
            self.watch(dir, generation, cancel);
        }
    }

    fn start_source(&self, location: &Location, cancel: Arc<AtomicBool>, tx: async_channel::Sender<Loaded>) {
        let runtime = &self.ctx.runtime;
        let hidden = self.show_hidden.get();
        match location.clone() {
            Location::Dir(dir) if self.is_searching() => {
                let query = self.filter_entry.text().to_string();
                runtime.spawn(async move {
                    let (found_tx, found) = async_channel::unbounded();
                    let root = dir.clone();
                    let forward = async {
                        while let Ok(evt) = found.recv().await {
                            let _ = match evt {
                                SearchEvent::Batch(b) => {
                                    let items = b.into_iter().map(|e| {
                                        let up = e.path.parent().unwrap_or(&root);
                                        let location = up.strip_prefix(&root).unwrap_or(up).to_string_lossy();
                                        let location = if location.is_empty() { "This folder".into() } else { location.into_owned() };
                                        (e, Some(Origin { location, ..Default::default() }))
                                    });
                                    tx.send(Loaded::Items(items.collect())).await
                                }
                                SearchEvent::Done { .. } => tx.send(Loaded::Done).await,
                            };
                        }
                    };
                    tokio::join!(recursive_search_async(dir, query, hidden, cancel, found_tx), forward);
                });
            }
            Location::Dir(dir) => {
                let timeout = runtime.mounts.is_remote_path(&dir).then_some(runtime.remote_timeout);
                runtime.spawn(async move {
                    let (scan_tx, scan) = async_channel::unbounded();
                    let forward = async {
                        while let Ok(evt) = scan.recv().await {
                            let _ = match evt {
                                ScanEvent::Batch(b) => tx.send(Loaded::Items(b.into_iter().map(|e| (e, None)).collect())).await,
                                ScanEvent::Done { .. } => tx.send(Loaded::Done).await,
                                ScanEvent::Error(e) => tx.send(Loaded::Failed(explain(&e))).await,
                            };
                        }
                    };
                    tokio::join!(scan_directory_batched(dir, hidden, timeout, cancel, scan_tx), forward);
                });
            }
            Location::Archive { file, inner } => {
                runtime.spawn(async move {
                    let listed = list_archive_dir(file, inner, move || !cancel.load(Atomic::Relaxed)).await;
                    let _ = match listed {
                        Ok(v) => {
                            let _ = tx.send(Loaded::Items(v.into_iter().map(|e| (e, None)).collect())).await;
                            tx.send(Loaded::Done).await
                        }
                        Err(e) => tx.send(Loaded::Failed(explain(&e))).await,
                    };
                });
            }
            Location::Trash => {
                let roots = self.ctx.trash_roots();
                runtime.spawn_blocking(move || {
                    for root in roots {
                        // A volume whose trash cannot be read must not hide the others.
                        let Ok(list) = trash::list_trash_sync(&root) else { continue };
                        let items = list.into_iter().filter_map(|t| {
                            let mut entry = read_entry(&t.trash_path)?;
                            entry.name = display_name(&t.original_path);
                            entry.is_hidden = false;
                            let location = t.original_path.parent().unwrap_or(Path::new("/")).to_string_lossy().into_owned();
                            let deleted = t.deletion_date.replace('T', " ");
                            Some((entry, Some(Origin { location, deleted })))
                        });
                        let _ = tx.send_blocking(Loaded::Items(items.collect()));
                        if cancel.load(Atomic::Relaxed) {
                            return;
                        }
                    }
                    let _ = tx.send_blocking(Loaded::Done);
                });
            }
        }
    }

    fn watch(&self, dir: PathBuf, generation: u64, cancel: Arc<AtomicBool>) {
        let (tx, rx) = async_channel::unbounded();
        self.ctx.runtime.spawn(watch_directory(dir, cancel, tx));
        let weak = glib::clone::Downgrade::downgrade(self);
        glib::spawn_future_local(async move {
            use glib::clone::Upgrade;
            while let Ok(evt) = rx.recv().await {
                let Some(pane) = weak.upgrade().filter(|p: &FilePane| p.is_current(generation)) else { return };
                match evt {
                    WatchEvent::DirectoryChanged(c) => match c.names {
                        // Items may still be missing while the first listing is under way.
                        Some(names) => pane.reread(names.iter().map(|n| c.dir.join(n)).collect(), generation).await,
                        None => return pane.refresh(),
                    },
                    WatchEvent::DirectoryRemoved(gone) => return pane.folder_removed(gone, generation),
                }
            }
        });
    }

    /// Goes to the closest folder that still exists, unless the folder was only renamed.
    fn folder_removed(&self, gone: PathBuf, generation: u64) {
        let pane = self.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_millis(300)).await;
            let found = pane.ctx.blocking(move || gone.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf)).await;
            if !pane.is_current(generation) {
                return;
            }
            match found.flatten() {
                Some(dir) if Location::Dir(dir.clone()) == pane.location() => pane.load(),
                Some(dir) => pane.open(Location::from_path(&dir, pane.ctx.home_trash())),
                None => pane.open(Location::Dir("/".into())),
            }
        });
    }

    /// Reads single files again after they changed, appeared or went away.
    async fn reread(&self, paths: Vec<PathBuf>, generation: u64) {
        let read = self.ctx.blocking(move || paths.into_iter().map(|p| (read_entry(&p), p)).collect::<Vec<_>>());
        let Some(read) = read.await.filter(|_| self.is_current(generation)) else { return };
        let mut gone = HashSet::new();
        let mut new = Vec::new();
        let (mut moved, mut folders) = (false, false);
        for (entry, path) in read {
            let known = self.by_path.borrow().get(&path).cloned();
            match (known, entry) {
                (Some(obj), Some(e)) => moved |= self.update_item(&obj, e),
                (Some(obj), None) => {
                    folders |= obj.with_entry(|e| e.is_dir);
                    gone.insert(path);
                }
                (None, Some(e)) if !self.is_searching() && (self.show_hidden.get() || !e.is_hidden) => {
                    folders |= e.is_dir;
                    new.push((e, None));
                }
                _ => {}
            }
        }
        self.remove_items(&gone);
        self.add_items(new);
        self.measure();
        if moved {
            self.sorter.changed(SorterChange::Different);
        }
        self.contents_changed();
        self.update_message();
        if folders {
            self.emit(PaneEvent::Folders);
        }
    }

    /// Returns true if the item may belong to another place in the order.
    fn update_item(&self, obj: &ThunderFileObject, new: FileEntry) -> bool {
        let old = obj.entry();
        if *old == new {
            return false;
        }
        let moved = match self.sort.get().0 {
            Some(Column::Size) => old.size_bytes != new.size_bytes,
            Some(Column::Modified) => old.modified_ts != new.modified_ts,
            Some(Column::Type) => old.mime != new.mime,
            _ => false,
        } || old.is_dir != new.is_dir;
        obj.set_entry(new);
        moved
    }

    /// Finds the largest file again, and draws the bars anew if it has changed.
    fn measure(&self) {
        let size = |o: &ThunderFileObject| o.with_entry(|e| if e.is_dir { 0 } else { e.size_bytes });
        let largest = self.by_path.borrow().values().map(size).max().unwrap_or(0);
        self.set_largest(largest);
    }

    fn set_largest(&self, size: u64) {
        if self.largest.replace(size) != size {
            self.touch_shown();
        }
    }

    /// Draws the items on screen again.
    fn touch_shown(&self) {
        let shown: Vec<_> = self.by_path.borrow().values().filter(|o| o.is_shown()).cloned().collect();
        shown.iter().for_each(ThunderFileObject::touch);
    }

    /// Sorts many items in the background, so that the list only has to merge them.
    async fn sorted(&self, mut items: Vec<Item>) -> Vec<Item> {
        if items.len() < 1000 {
            return items;
        }
        let (sort, folders_first) = (self.sort.get(), self.ctx.cfg.folders_first);
        let sorting = self.ctx.blocking(move || {
            items.sort_by(|a, b| compare_items((&a.0, a.1.as_ref()), (&b.0, b.1.as_ref()), sort, folders_first));
            items
        });
        sorting.await.unwrap_or_default()
    }

    fn add_items(&self, items: Vec<Item>) {
        let largest = items.iter().filter(|(e, _)| !e.is_dir).map(|(e, _)| e.size_bytes).max().unwrap_or(0);
        self.set_largest(largest.max(self.largest.get()));
        let mut objects = Vec::with_capacity(items.len());
        {
            let mut map = self.by_path.borrow_mut();
            for (e, origin) in items {
                let path = e.path.clone();
                if let Some(known) = map.get(&path) {
                    known.set_entry(e);
                    continue;
                }
                let obj = match origin {
                    Some(o) => ThunderFileObject::with_origin(e, o),
                    None => ThunderFileObject::new(e),
                };
                map.insert(path, obj.clone());
                objects.push(obj);
            }
        }
        if !objects.is_empty() {
            // Items that arrive while a folder is read must not push its start out of view.
            let at_start = self.loading.get() && self.store.n_items() > 0 && self.scroll.vadjustment().value() < 1.0;
            let on_first = at_start && self.has_focus() && self.cursor() == Some(0);
            self.store.splice(self.store.n_items(), 0, &objects);
            if at_start {
                glib::idle_add_local_once(glib::clone!(
                    #[weak(rename_to = pane)]
                    self,
                    move || if pane.selection.n_items() > 0 {
                        pane.show_position(0, false, on_first);
                    }
                ));
            }
            self.message.set_visible(false);
            if self.rest.is_focus() {
                self.focus_files();
            }
        }
        self.select_pending();
    }

    fn remove_items(&self, gone: &HashSet<PathBuf>) {
        if gone.is_empty() {
            return;
        }
        // The item after the last removed one gets the focus, so that Delete can be pressed again.
        let next = self.cursor().filter(|c| self.path_at(*c).is_some_and(|p| gone.contains(&p)));
        let had_focus = self.has_focus();
        if had_focus && next.is_some() {
            self.rest_focus();
        }
        {
            let mut map = self.by_path.borrow_mut();
            gone.iter().for_each(|p| {
                map.remove(p);
            });
        }
        self.release_memory(gone.len());
        let is_gone = |i: u32| {
            self.store.item(i).and_downcast::<ThunderFileObject>().is_some_and(|o| o.with_entry(|e| gone.contains(&e.path)))
        };
        let mut end = self.store.n_items();
        while end > 0 {
            if !is_gone(end - 1) {
                end -= 1;
                continue;
            }
            let mut start = end - 1;
            while start > 0 && is_gone(start - 1) {
                start -= 1;
            }
            self.store.splice(start, end - start, &[] as &[ThunderFileObject]);
            end = start;
        }
        self.measure();
        let n = self.selection.n_items();
        if let (Some(pos), true) = (next, n > 0) {
            if self.selection.selection().is_empty() {
                self.show_position(pos.min(n - 1), true, had_focus);
            }
            if self.rest.is_focus() {
                self.focus_files();
            }
        }
    }

    /// Makes the list equal to a new listing.
    fn replace_items(&self, items: Vec<Item>) {
        let names: HashSet<&PathBuf> = items.iter().map(|(e, _)| &e.path).collect();
        let gone: HashSet<PathBuf> = self.by_path.borrow().keys().filter(|p| !names.contains(p)).cloned().collect();
        self.remove_items(&gone);
        let mut moved = false;
        let mut new = Vec::new();
        for (e, origin) in items {
            let known = self.by_path.borrow().get(&e.path).cloned();
            match known {
                Some(obj) => moved |= self.update_item(&obj, e),
                None => new.push((e, origin)),
            }
        }
        self.add_items(new);
        self.measure();
        if moved {
            self.sorter.changed(SorterChange::Different);
        }
    }

    fn contents_changed(&self) {
        if self.contents_queued.replace(true) {
            return;
        }
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move || {
                pane.contents_queued.set(false);
                pane.path_sum.set_text(&pane.summary().0);
                pane.emit(PaneEvent::Contents);
            }
        ));
    }

    /// Explains an empty list.
    fn update_message(&self) {
        let problem = self.problem.borrow().clone();
        let empty = self.selection.n_items() == 0;
        let filtering = !self.filter_text.borrow().is_empty() || self.is_searching();
        let (icon, text) = match (&problem, self.loading.get(), filtering, self.location()) {
            (Some(p), ..) => ("dialog-warning-symbolic", p.clone()),
            (_, true, true, _) if self.is_searching() => ("system-search-symbolic", "Searching…".into()),
            (_, true, ..) => ("folder-open-symbolic", "Loading…".into()),
            (_, _, true, _) => ("system-search-symbolic", "Nothing matches".into()),
            (_, _, _, Location::Trash) => ("user-trash-symbolic", "The trash is empty".into()),
            _ => ("folder-open-symbolic", EMPTY.into()),
        };
        if text == EMPTY && self.ctx.own_icons() {
            self.ctx.set_empty_folder(&self.message_icon, 72);
        } else {
            self.message_icon.set_pixel_size(56);
            self.message_icon.set_icon_name(Some(icon));
        }
        self.message_label.set_text(&text);
        self.message.set_visible(empty);
    }

    fn update_banner(&self) {
        while let Some(b) = self.banner_buttons.first_child() {
            self.banner_buttons.remove(&b);
        }
        let button = |text: &str, action: &str| {
            let b = Button::with_label(text);
            b.set_action_name(Some(action));
            b.set_focus_on_click(false);
            self.banner_buttons.append(&b);
            b
        };
        let location = self.location();
        match &location {
            Location::Archive { file, .. } => {
                self.banner_label.set_text(&format!("Inside {} — files here are read-only", display_name(file)));
                button("Extract here", "win.extract");
                button("Extract to…", "win.extract-to");
            }
            Location::Trash => {
                self.banner_label.set_text("Items stay here until you restore them or empty the trash");
                button("Restore", "win.restore");
                button("Empty trash", "win.empty-trash").add_css_class("destructive-action");
            }
            Location::Dir(_) => {}
        }
        self.banner.set_visible(!matches!(location, Location::Dir(_)));
    }

    /// Reacts to something that happened elsewhere in the program.
    pub fn app_event(&self, evt: &AppEvent) {
        match evt {
            AppEvent::FolderColors => {
                let folders: Vec<_> = self.by_path.borrow().values().filter(|o| o.with_entry(|e| e.is_dir)).cloned().collect();
                folders.iter().for_each(ThunderFileObject::touch);
            }
            AppEvent::NewDay => self.touch_shown(),
            AppEvent::CutFiles | AppEvent::Icons => {
                let all: Vec<_> = self.by_path.borrow().values().cloned().collect();
                all.iter().for_each(ThunderFileObject::touch);
            }
            AppEvent::DirDirty(dir) => match self.location() {
                Location::Trash if self.ctx.trash_roots().iter().any(|r| dir.starts_with(r)) => self.refresh(),
                Location::Dir(here) if self.is_searching() => {
                    let inside = |o: &&ThunderFileObject| o.with_entry(|e| e.path.parent() == Some(dir));
                    let paths: Vec<_> =
                        self.by_path.borrow().values().filter(inside).map(|o| o.entry().path.clone()).collect();
                    if dir.starts_with(here) && !paths.is_empty() {
                        let (pane, generation) = (self.clone(), self.generation.get());
                        glib::spawn_future_local(async move { pane.reread(paths, generation).await });
                    }
                }
                // Local folders are watched. Changes on a server are not always reported.
                Location::Dir(here) if here == *dir && self.ctx.runtime.mounts.is_remote_path(dir) => self.refresh(),
                _ => {}
            },
            AppEvent::Renamed(pairs) => {
                let mut changed = false;
                for tab in self.tabs.borrow_mut().iter_mut() {
                    let visits = tab.back.iter_mut().chain(&mut tab.forward).map(|v| (v, false));
                    for (visit, shown) in visits.chain([(&mut tab.here, true)]) {
                        if let Some(l) = pairs.iter().find_map(|(from, to)| visit.location.renamed(from, to)) {
                            visit.location = l;
                            changed |= shown;
                        }
                    }
                }
                if changed {
                    self.show_location();
                }
            }
            AppEvent::Bookmarks | AppEvent::Actions | AppEvent::Jobs | AppEvent::Devices | AppEvent::Shelf => {}
        }
    }
}

fn explain(e: &ThunderError) -> String {
    match e {
        ThunderError::PermissionDenied(_) => "You are not allowed to see what is in here".into(),
        ThunderError::NotFound(_) => "This folder no longer exists".into(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Locations and tabs
// ---------------------------------------------------------------------------

/// What a typed path or address leads to.
pub enum Target {
    /// A location, and the items to select in it.
    Place(Location, Vec<PathBuf>),
    /// Has to be connected first.
    Address(String),
}

/// Finds out what `text` means. Reads the disk.
pub fn resolve_target(text: &str, base: &Path, home_trash: &Path) -> Result<Target, String> {
    let text = text.trim_end_matches(['\n', '\r']);
    if text.starts_with("trash:") {
        return Ok(Target::Place(Location::Trash, Vec::new()));
    }
    let scheme = text.split_once("://").map(|s| s.0).filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()));
    let path = match scheme {
        Some("file") => gio::File::for_uri(text).path().ok_or("This address has no path")?,
        Some(_) => return Ok(Target::Address(text.trim().to_string())),
        None => base.join(expand_tilde(text)),
    };
    // Takes ".." and "." out without following links, so that the path stays as it was written.
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            std::path::Component::CurDir => {}
            other => clean.push(other),
        }
    }
    let meta = std::fs::metadata(&clean);
    if meta.as_ref().is_ok_and(|m| m.is_dir()) {
        return Ok(Target::Place(Location::from_path(&clean, home_trash), Vec::new()));
    }
    if meta.is_ok() || clean.is_symlink() {
        if detect_archive_format(&clean).is_some() {
            return Ok(Target::Place(Location::Archive { file: clean, inner: String::new() }, Vec::new()));
        }
        let up = clean.parent().unwrap_or(Path::new("/"));
        return Ok(Target::Place(Location::from_path(up, home_trash), vec![clean.clone()]));
    }
    // A folder inside an archive, as shown in the path bar.
    if let Some(file) = clean.ancestors().find(|p| p.is_file()).filter(|p| detect_archive_format(p).is_some()) {
        let inner = clean.strip_prefix(file).unwrap_or(Path::new("")).to_string_lossy().into_owned();
        return Ok(Target::Place(Location::Archive { file: file.to_path_buf(), inner }, Vec::new()));
    }
    Err(match meta {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => format!("You are not allowed to open {}", clean.display()),
        _ => format!("{} does not exist", clean.display()),
    })
}

impl FilePane {
    pub fn location(&self) -> Location {
        self.tabs.borrow()[self.active.get()].here.location.clone()
    }

    /// The location an entry leads to when it is opened, if it is a folder or an archive.
    pub fn location_of(&self, entry: &FileEntry) -> Option<Location> {
        match self.location() {
            Location::Archive { file, .. } => {
                entry.is_dir.then(|| Location::Archive { file, inner: entry.path.to_string_lossy().into_owned() })
            }
            _ if entry.is_dir => Some(Location::from_path(&entry.path, self.ctx.home_trash())),
            _ if entry.is_archive() => Some(Location::Archive { file: entry.path.clone(), inner: String::new() }),
            _ => None,
        }
    }

    /// Shows another location in the current tab.
    pub fn open(&self, location: Location) {
        self.open_and_select(location, Vec::new());
    }

    pub fn open_and_select(&self, location: Location, select: Vec<PathBuf>) {
        if location == self.location() {
            self.pending_select.replace(select);
            if self.pending_select.borrow().is_empty() {
                self.hide_filter();
                self.refresh();
            } else {
                self.select_pending();
            }
            return;
        }
        let cursor = self.cursor_path();
        {
            let mut tabs = self.tabs.borrow_mut();
            let tab = &mut tabs[self.active.get()];
            tab.here.cursor = cursor;
            let old = std::mem::replace(&mut tab.here, Visit { location, cursor: None });
            tab.back.push(old);
            tab.forward.clear();
            if tab.back.len() > MAX_HISTORY {
                tab.back.remove(0);
            }
        }
        self.pending_select.replace(select);
        self.show_tab();
    }

    /// Opens what the user typed: a path, an address, or a file to select.
    pub fn go(&self, text: &str) {
        let (text, base, trash) = (text.to_string(), self.location().nearest_folder(), self.ctx.home_trash().to_path_buf());
        let pane = self.clone();
        glib::spawn_future_local(async move {
            match pane.ctx.blocking(move || resolve_target(&text, &base, &trash)).await {
                Some(Ok(Target::Place(l, select))) => pane.open_and_select(l, select),
                Some(Ok(Target::Address(a))) => pane.emit(PaneEvent::Address(a)),
                Some(Err(e)) => pane.ctx.jobs.toast(&e),
                None => {}
            }
        });
    }

    pub fn go_path(&self, path: &Path) {
        if path.as_os_str() == crate::ui::location::TRASH_URI {
            return self.open(Location::Trash);
        }
        // Not through text, which could not hold every file name.
        let (path, trash) = (path.to_path_buf(), self.ctx.home_trash().to_path_buf());
        let pane = self.clone();
        glib::spawn_future_local(async move {
            let shown = display_name(&path);
            let known = path.clone();
            let is_dir = pane.ctx.blocking(move || known.is_dir()).await;
            match is_dir {
                Some(true) => pane.open(Location::from_path(&path, &trash)),
                Some(false) => pane.ctx.jobs.toast(&format!("{shown} is not available")),
                None => {}
            }
        });
    }

    pub fn can_go_back(&self) -> bool {
        !self.tabs.borrow()[self.active.get()].back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.tabs.borrow()[self.active.get()].forward.is_empty()
    }

    pub fn go_back(&self, forward: bool) {
        let cursor = self.cursor_path();
        {
            let mut tabs = self.tabs.borrow_mut();
            let Tab { here, back, forward: ahead } = &mut tabs[self.active.get()];
            let (from, to) = if forward { (ahead, back) } else { (back, ahead) };
            let Some(next) = from.pop() else { return };
            here.cursor = cursor;
            to.push(std::mem::replace(here, next));
        }
        self.restore_cursor();
        self.show_tab();
    }

    pub fn go_up(&self) {
        if let Some((up, child)) = self.location().parent(self.ctx.home_trash()) {
            self.open_and_select(up, vec![child]);
        }
    }

    fn restore_cursor(&self) {
        let cursor = self.tabs.borrow()[self.active.get()].here.cursor.clone();
        self.pending_select.replace(cursor.into_iter().collect());
    }

    /// Shows the current tab's location.
    fn show_tab(&self) {
        self.hide_filter();
        self.show_location();
        self.load();
    }

    fn show_location(&self) {
        if let Some(bar) = self.pathbar.get() {
            bar.set_location(&self.location());
        }
        self.rebuild_tabs();
        self.emit(PaneEvent::Location);
    }

    /// Starts showing files. Call it once the pane is on screen.
    pub fn start(&self) {
        self.show_tab();
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.borrow().len()
    }

    /// The tabs for the saved session, and which one is shown.
    pub fn stored_tabs(&self) -> (Vec<PathBuf>, usize) {
        (self.tabs.borrow().iter().map(|t| t.here.location.stored()).collect(), self.active.get())
    }

    pub fn new_tab(&self, location: Location, switch: bool) {
        self.insert_tab(Tab::new(location), switch);
    }

    fn insert_tab(&self, tab: Tab, switch: bool) {
        self.save_cursor();
        let at = self.active.get() + 1;
        self.tabs.borrow_mut().insert(at, tab);
        if switch {
            self.active.set(at);
            self.pending_select.take();
            self.show_tab();
        } else {
            self.rebuild_tabs();
        }
    }

    fn save_cursor(&self) {
        let cursor = self.cursor_path();
        self.tabs.borrow_mut()[self.active.get()].here.cursor = cursor;
    }

    /// Returns false if it is the last tab, which stays.
    pub fn close_tab(&self, index: usize) -> bool {
        let active = self.active.get();
        {
            let mut tabs = self.tabs.borrow_mut();
            if tabs.len() < 2 || index >= tabs.len() {
                return false;
            }
            self.closed.borrow_mut().push(tabs.remove(index).here.location);
            let shown = if index < active { active - 1 } else { active.min(tabs.len() - 1) };
            self.active.set(shown);
        }
        if index == active {
            self.restore_cursor();
            self.show_tab();
        } else {
            self.rebuild_tabs();
        }
        true
    }

    pub fn close_current_tab(&self) -> bool {
        self.close_tab(self.active.get())
    }

    pub fn reopen_tab(&self) {
        let last = self.closed.borrow_mut().pop();
        if let Some(l) = last {
            self.new_tab(l, true);
        }
    }

    pub fn switch_tab(&self, index: usize) {
        if index == self.active.get() || index >= self.tab_count() {
            return;
        }
        self.save_cursor();
        self.active.set(index);
        self.restore_cursor();
        self.show_tab();
    }

    pub fn cycle_tab(&self, step: isize) {
        let n = self.tab_count() as isize;
        self.switch_tab((self.active.get() as isize + step).rem_euclid(n) as usize);
    }

    /// Moves a tab. The same tab stays in front.
    fn move_tab(&self, from: usize, to: usize) {
        let n = self.tab_count();
        if from == to || from >= n || to >= n {
            return;
        }
        {
            let mut tabs = self.tabs.borrow_mut();
            let tab = tabs.remove(from);
            tabs.insert(to, tab);
        }
        let active = self.active.get();
        self.active.set(match active {
            a if a == from => to,
            a if from < a && a <= to => a - 1,
            a if to <= a && a < from => a + 1,
            a => a,
        });
        self.rebuild_tabs();
    }

    fn rebuild_tabs(&self) {
        while let Some(c) = self.tab_box.first_child() {
            self.tab_box.remove(&c);
        }
        let tabs: Vec<Location> = self.tabs.borrow().iter().map(|t| t.here.location.clone()).collect();
        self.tabbar.set_visible(tabs.len() > 1);
        if tabs.len() < 2 {
            return;
        }
        for (i, location) in tabs.iter().enumerate() {
            let pill = GtkBox::new(Orientation::Horizontal, 2);
            pill.add_css_class("thunder-tab");
            if i == self.active.get() {
                pill.add_css_class("thunder-tab-active");
            }
            pill.set_tooltip_text(Some(&location.display()));
            let title = Label::builder()
                .label(location.title())
                .ellipsize(gtk4::pango::EllipsizeMode::Middle)
                .max_width_chars(22)
                .build();
            let close = Button::from_icon_name("window-close-symbolic");
            close.set_focus_on_click(false);
            close.set_tooltip_text(Some("Close tab"));
            pill.append(&title);
            pill.append(&close);
            close.connect_clicked(glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move |_| {
                    pane.close_tab(i);
                }
            ));

            let click = GestureClick::builder().button(0).build();
            click.connect_released(glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move |g, _, _, _| match g.current_button() {
                    1 => pane.switch_tab(i),
                    2 => {
                        pane.close_tab(i);
                    }
                    _ => {}
                }
            ));
            pill.add_controller(click);

            let id = self.widget.as_ptr() as usize;
            let drag = DragSource::new();
            drag.set_actions(gdk::DragAction::MOVE);
            drag.connect_prepare(glib::clone!(
                #[weak]
                pill,
                #[upgrade_or_default]
                move |d, x, y| {
                    let picture = gtk4::WidgetPaintable::new(Some(&pill)).current_image();
                    d.set_icon(Some(&picture), x as i32, y as i32);
                    Some(gdk::ContentProvider::for_value(&DraggedTab { pane: id, tab: i }.to_value()))
                }
            ));
            pill.add_controller(drag);
            let reorder = gtk4::DropTarget::new(DraggedTab::static_type(), gdk::DragAction::MOVE);
            reorder.connect_drop(glib::clone!(
                #[weak(rename_to = pane)]
                self,
                #[upgrade_or]
                false,
                move |_, value, _, _| {
                    let Some(from) = value.get::<DraggedTab>().ok().filter(|t| t.pane == id).map(|t| t.tab) else {
                        return false;
                    };
                    // The bar is rebuilt, which must not happen while its own event is handled.
                    glib::idle_add_local_once(move || pane.move_tab(from, i));
                    true
                }
            ));
            pill.add_controller(reorder);

            let dest = match location {
                Location::Dir(d) => Some(Dest::Folder(d.clone())),
                Location::Trash => Some(Dest::Trash),
                Location::Archive { .. } => None,
            };
            pill.add_controller(dnd::drop_target(&self.ctx, move |_, _, _| dest.clone()));
            // Holding files over a tab brings it to the front.
            let hover = gtk4::DropControllerMotion::new();
            hover.connect_enter(glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move |c, _, _| {
                    let c = c.clone();
                    if c.drop().is_some_and(|d| d.formats().contains_type(gdk::FileList::static_type())) {
                        glib::timeout_add_local_once(
                            Duration::from_millis(700),
                            glib::clone!(
                                #[weak]
                                pane,
                                move || if c.contains_pointer() {
                                    pane.switch_tab(i);
                                }
                            ),
                        );
                    }
                }
            ));
            pill.add_controller(hover);
            self.tab_box.append(&pill);
        }
        let add = Button::from_icon_name("list-add-symbolic");
        add.set_has_frame(false);
        add.set_focus_on_click(false);
        add.set_tooltip_text(Some(&self.ctx.keys.tooltip("New tab", "new-tab")));
        add.set_action_name(Some("win.new-tab"));
        self.tab_box.append(&add);
    }

    pub fn edit_path(&self, text: Option<&str>) {
        if let Some(bar) = self.pathbar.get() {
            bar.edit(text);
        }
    }

    // -- Filter and search ----------------------------------------------------------------------

    /// Whether the results of a search in subfolders are shown.
    pub fn is_searching(&self) -> bool {
        self.filter_bar.get_visible() && self.subfolders.is_active() && !self.filter_entry.text().trim().is_empty()
    }

    pub fn open_filter(&self, subfolders: bool) {
        let can_search = self.location().folder().is_some();
        self.subfolders.set_visible(can_search);
        self.filter_bar.set_visible(true);
        self.subfolders.set_active(subfolders && can_search);
        self.filter_entry.grab_focus();
        self.filter_entry.select_region(0, -1);
    }

    pub fn filter_is_open(&self) -> bool {
        self.filter_bar.get_visible()
    }

    pub fn close_filter(&self) {
        let selected = self.selected_paths();
        self.filter_entry.set_text("");
        self.filter_changed(false);
        self.hide_filter();
        self.focus_files();
        // Without the filter, the selected item may be far away.
        if !selected.is_empty() && !self.loading.get() {
            self.select_paths(&selected);
        }
    }

    fn hide_filter(&self) {
        self.filter_bar.set_visible(false);
        self.filter_text.replace(String::new());
        self.subfolders.set_active(false);
        self.filter_entry.set_text("");
        if let Some(t) = self.search_timer.take() {
            t.remove();
        }
        self.filter.changed(FilterChange::LessStrict);
    }

    fn filter_changed(&self, typing: bool) {
        if !self.filter_bar.get_visible() {
            return;
        }
        if let Some(t) = self.search_timer.take() {
            t.remove();
        }
        let was_search = self.columns.iter().any(|(c, col)| *c == Column::Location && col.is_visible())
            && self.location() != Location::Trash;
        if self.is_searching() {
            // The search does the matching, against more than what is shown now.
            self.filter_text.replace(String::new());
            let start = glib::clone!(
                #[weak(rename_to = pane)]
                self,
                move || {
                    pane.search_timer.take();
                    pane.filter.changed(FilterChange::Different);
                    pane.load();
                }
            );
            let wait = Duration::from_millis(if typing { 300 } else { 0 });
            self.search_timer.replace(Some(glib::timeout_add_local_once(wait, start)));
        } else {
            self.filter_text.replace(self.filter_entry.text().trim().to_string());
            self.filter.changed(FilterChange::Different);
            if was_search {
                self.load();
            }
            self.update_message();
        }
    }
}

// ---------------------------------------------------------------------------
// View, selection and keyboard cursor
// ---------------------------------------------------------------------------

impl FilePane {
    pub fn view_mode(&self) -> ViewMode {
        self.view.get()
    }

    pub fn set_view_mode(&self, mode: ViewMode) {
        if self.view.replace(mode) == mode {
            return;
        }
        let selected = self.selected_paths();
        let had_focus = self.has_focus();
        self.rebuild_factories();
        self.apply_view();
        self.emit(PaneEvent::View);
        // The new view has no size yet and could not scroll.
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move || {
                if !selected.is_empty() {
                    pane.select_paths(&selected);
                } else if had_focus {
                    pane.focus_files();
                }
            }
        ));
    }

    fn view_widget(&self) -> gtk4::Widget {
        match self.view.get() {
            ViewMode::List => self.column_view.clone().upcast(),
            _ => self.grid_view.clone().upcast(),
        }
    }

    fn apply_view(&self) {
        let list = self.view.get() == ViewMode::List;
        // Only the visible view gets the files: a hidden one would lay them out for nothing.
        self.column_view.set_model(list.then_some(&self.selection));
        self.grid_view.set_model((!list).then_some(&self.selection));
        self.scroll.set_child(Some(&self.view_widget()));
    }

    fn rebuild_factories(&self) {
        let hidden = self.show_hidden.get();
        let make = |kind, px| factory(&self.ctx, kind, px, hidden, &self.largest);
        if self.view.get() == ViewMode::Compact {
            self.grid_view.add_css_class("thunder-compact");
        } else {
            self.grid_view.remove_css_class("thunder-compact");
        }
        match self.view.get() {
            ViewMode::List => {
                self.name_column.set_factory(Some(&make(CellKind::Name, self.icon_list.get())));
                for (id, col) in &self.columns {
                    col.set_factory(Some(&make(CellKind::Text(*id), 0)));
                }
            }
            ViewMode::Grid => self.grid_view.set_factory(Some(&make(CellKind::Grid, self.icon_grid.get()))),
            ViewMode::Compact => self.grid_view.set_factory(Some(&make(CellKind::Compact, self.icon_list.get()))),
        }
        self.fit_grid_columns();
    }

    /// GTK builds about thirty rows of cells for every column a grid is allowed to have, on
    /// screen or not. So the limit follows the width: as many as the narrowest cell could fit.
    fn fit_grid_columns(&self) {
        let narrowest = match self.view.get() {
            ViewMode::Grid => self.icon_grid.get().max(64),
            ViewMode::Compact => 140,
            ViewMode::List => return,
        };
        let width = self.scroll.hadjustment().page_size() as i32;
        let columns = (width / narrowest).max(1) as u32;
        if width > 0 && self.grid_view.max_columns() != columns {
            self.grid_view.set_max_columns(columns);
        }
    }

    pub fn icon_sizes(&self) -> (i32, i32) {
        (self.icon_list.get(), self.icon_grid.get())
    }

    /// Changes the icon size of the current view by one step; 0 goes back to the normal size.
    pub fn zoom(&self, step: i32) {
        let (cell, sizes, normal): (_, &[i32], _) = match self.view.get() {
            ViewMode::Grid => (&self.icon_grid, &GRID_SIZES, self.ctx.cfg.icon_size_grid),
            _ => (&self.icon_list, &LIST_SIZES, self.ctx.cfg.icon_size_list),
        };
        let old = cell.get();
        let new = match step {
            0 => normal,
            s if s > 0 => sizes.iter().copied().find(|x| *x > old).unwrap_or(old),
            _ => sizes.iter().copied().rev().find(|x| *x < old).unwrap_or(old),
        };
        if new != old {
            cell.set(new);
            self.rebuild_factories();
            self.emit(PaneEvent::View);
        }
    }

    pub fn sort(&self) -> Sort {
        self.sort.get()
    }

    pub fn set_sort(&self, (column, order): Sort) {
        let col = column.and_then(|c| self.columns.iter().find(|(id, _)| *id == c)).map_or(&self.name_column, |(_, c)| c);
        let order = if order == SortOrder::Descending { gtk4::SortType::Descending } else { gtk4::SortType::Ascending };
        if self.column_view.sorter().and_downcast::<gtk4::ColumnViewSorter>().and_then(|s| s.primary_sort_column()).as_ref() != Some(col) {
            // GTK leaves the arrow on the old column otherwise.
            self.column_view.sort_by_column(None, order);
        }
        self.column_view.sort_by_column(Some(col), order);
    }

    pub fn set_show_hidden(&self, show: bool) {
        if self.show_hidden.replace(show) == show {
            return;
        }
        // Item counts of folders depend on it too.
        self.by_path.borrow().values().for_each(|o| o.set_child_count(ChildCount::Unknown));
        self.rebuild_factories();
        self.refresh();
    }

    pub fn entry_at(&self, pos: u32) -> Option<Rc<FileEntry>> {
        self.selection.item(pos).and_downcast::<ThunderFileObject>().map(|o| o.entry())
    }

    fn path_at(&self, pos: u32) -> Option<PathBuf> {
        self.entry_at(pos).map(|e| e.path.clone())
    }

    /// Whether the folder shown has an item with this name, as far as is known.
    pub fn has_name(&self, name: &str) -> bool {
        self.location().folder().is_some_and(|dir| self.by_path.borrow().contains_key(&dir.join(name)))
    }

    pub fn item_count(&self) -> u32 {
        self.selection.n_items()
    }

    pub fn is_loading(&self) -> bool {
        self.loading.get()
    }

    pub fn selected(&self) -> Vec<Rc<FileEntry>> {
        let bits = self.selection.selection();
        let Some((iter, first)) = gtk4::BitsetIter::init_first(&bits) else { return Vec::new() };
        std::iter::once(first).chain(iter).filter_map(|i| self.entry_at(i)).collect()
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected().iter().map(|e| e.path.clone()).collect()
    }

    pub fn select_all(&self) {
        self.selection.select_all();
    }

    pub fn select_none(&self) {
        self.selection.unselect_all();
    }

    pub fn invert_selection(&self) {
        let all = gtk4::Bitset::new_range(0, self.selection.n_items());
        let inverted = all.copy();
        inverted.difference(&self.selection.selection());
        self.selection.set_selection(&inverted, &all);
    }

    /// Selects the items for which `wanted` is true and shows the first; returns how many.
    pub fn select_where(&self, wanted: impl Fn(&FileEntry) -> bool, focus: bool) -> u32 {
        let n = self.selection.n_items();
        let bits = gtk4::Bitset::new_empty();
        for i in 0..n {
            if self.entry_at(i).is_some_and(|e| wanted(&e)) {
                bits.add(i);
            }
        }
        let count = bits.size() as u32;
        if count > 0 {
            self.show_position(bits.minimum(), false, focus);
            self.selection.set_selection(&bits, &gtk4::Bitset::new_range(0, n));
        }
        count
    }

    pub fn select_paths(&self, paths: &[PathBuf]) {
        let set: HashSet<&PathBuf> = paths.iter().collect();
        self.select_where(|e| set.contains(&e.path), self.may_take_focus());
    }

    /// Selects these items now, or as soon as they appear.
    pub fn select_when_there(&self, paths: Vec<PathBuf>) {
        self.pending_select.replace(paths);
        self.select_pending();
    }

    fn select_pending(&self) {
        let wanted = self.pending_select.borrow().clone();
        if wanted.is_empty() {
            return;
        }
        let there = wanted.iter().filter(|p| self.by_path.borrow().contains_key(*p)).count();
        if there == 0 {
            return;
        }
        if there == wanted.len() {
            self.pending_select.borrow_mut().clear();
        }
        // The views update their rows when idle; before that, they cannot scroll to new ones.
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move || pane.select_paths(&wanted)
        ));
    }

    /// Scrolls to an item, and focuses or selects it if wanted.
    fn show_position(&self, pos: u32, select: bool, focus: bool) {
        let mut flags = ListScrollFlags::NONE;
        flags.set(ListScrollFlags::SELECT, select);
        flags.set(ListScrollFlags::FOCUS, focus);
        match self.view.get() {
            ViewMode::List => self.column_view.scroll_to(pos, None, flags, None),
            _ => self.grid_view.scroll_to(pos, flags, None),
        }
    }

    pub fn select_position(&self, pos: u32) {
        self.show_position(pos, true, true);
    }

    pub fn has_focus(&self) -> bool {
        self.widget.root().and_then(|r| r.focus()).is_some_and(|f| f.is_ancestor(&self.scroll) || f == self.rest)
    }

    /// Whether moving the keyboard focus to the files would not interrupt typing.
    fn may_take_focus(&self) -> bool {
        match self.widget.root().and_then(|r| r.focus()) {
            None => true,
            Some(f) => f.is_ancestor(&self.widget) && !f.is::<gtk4::Text>(),
        }
    }

    pub fn focus_files(&self) {
        if self.rest.is_focus() || !self.has_focus() {
            if self.selection.n_items() > 0 && self.view_widget().grab_focus() {
                self.rest.set_visible(false);
            } else {
                self.rest_focus();
                if self.selection.n_items() > 0 {
                    self.focus_when_drawn();
                }
            }
        }
    }

    /// A list that was just filled has no rows yet, and so nothing that could have the focus.
    /// Tries again with the next frames, unless something else gets the focus before.
    fn focus_when_drawn(&self) {
        let (rest, view, tries) = (self.rest.clone(), self.view_widget(), Cell::new(0));
        self.rest.add_tick_callback(move |_, _| {
            if !rest.is_focus() || tries.replace(tries.get() + 1) > 30 {
                return glib::ControlFlow::Break;
            }
            if view.is_mapped() && view.grab_focus() {
                rest.set_visible(false);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    /// Keeps the keyboard focus in this pane although no file can have it. Otherwise it would
    /// jump to some button, and the next key press would go there.
    fn rest_focus(&self) {
        self.rest.set_visible(true);
        self.rest.grab_focus();
    }

    /// Position of the item with the keyboard focus, or else of the first selected one.
    pub fn cursor(&self) -> Option<u32> {
        let focus = self.widget.root().and_then(|r| r.focus()).filter(|f| f.is_ancestor(&self.view_widget()));
        focus.and_then(|f| first_cell(&f)).and_then(|c| c.position()).or_else(|| {
            let bits = self.selection.selection();
            (!bits.is_empty()).then(|| bits.minimum())
        })
    }

    fn cursor_path(&self) -> Option<PathBuf> {
        self.path_at(self.cursor()?)
    }

    /// Moves the cursor by a number of items, as with the vim keys.
    pub fn move_cursor(&self, dx: i32, dy: i32) {
        let n = self.selection.n_items() as i64;
        if n == 0 {
            return;
        }
        let step = dx as i64 + dy as i64 * self.items_per_row() as i64;
        let pos = match self.cursor() {
            Some(c) => (c as i64 + step).clamp(0, n - 1),
            None => 0,
        };
        self.select_position(pos as u32);
    }

    pub fn cursor_to_edge(&self, last: bool) {
        let n = self.selection.n_items();
        if n > 0 {
            self.select_position(if last { n - 1 } else { 0 });
        }
    }

    fn items_per_row(&self) -> usize {
        if self.view.get() == ViewMode::List {
            return 1;
        }
        let mut rows: HashMap<i32, usize> = HashMap::new();
        let mut child = self.grid_view.first_child();
        while let Some(c) = child {
            if let Some(b) = c.compute_bounds(&self.grid_view).filter(|b| c.is_child_visible() && b.width() > 0.0) {
                *rows.entry(b.y() as i32).or_default() += 1;
            }
            child = c.next_sibling();
        }
        rows.into_values().max().unwrap_or(1)
    }

    /// Finds the next item whose name starts with the letters typed in quick succession.
    /// Returns false if `c` does not continue a name that is being typed.
    pub fn type_ahead(&self, c: char) -> bool {
        const PAUSE: Duration = Duration::from_millis(1000);
        let text = {
            let mut typed = self.typed.borrow_mut();
            if typed.1.is_none_or(|t| t.elapsed() > PAUSE) {
                typed.0.clear();
            }
            if typed.0.is_empty() && c == ' ' {
                return false;
            }
            typed.0.extend(c.to_lowercase());
            typed.1 = Some(Instant::now());
            typed.0.clone()
        };
        // The same letter again goes on to the next name starting with it.
        let first = text.chars().next().unwrap_or(c);
        let repeated = text.chars().count() > 1 && text.chars().all(|x| x == first);
        let n = self.selection.n_items();
        let from = self.cursor().unwrap_or(0);
        let find = |prefix: &str, start: u32| {
            (0..n).map(|i| (start + i) % n).find(|i| self.entry_at(*i).is_some_and(|e| e.name.to_lowercase().starts_with(prefix)))
        };
        let next = from + u32::from(text.chars().count() == 1 && self.cursor().is_some());
        let found = find(&text, next).or_else(|| if repeated { find(&first.to_string(), from + 1) } else { None });
        if let Some(pos) = found {
            self.select_position(pos);
        }
        true
    }

    fn activate(&self, pos: u32) {
        let selected = self.selected();
        let Some(entry) = self.entry_at(pos) else { return };
        let all = if selected.iter().any(|e| e.path == entry.path) { selected } else { vec![entry] };
        self.emit(PaneEvent::Open(all));
    }

    /// The widget the coordinates of `PaneEvent::Menu` belong to.
    pub fn menu_parent(&self) -> &Overlay {
        &self.overlay
    }

    /// A good place for a menu opened with the keyboard: at the focused item.
    pub fn menu_point(&self) -> (f64, f64) {
        let focus = self.widget.root().and_then(|r| r.focus()).filter(|f| f.is_ancestor(&self.view_widget()));
        focus
            .and_then(|f| f.compute_bounds(&self.overlay))
            .map_or((24.0, 24.0), |b| ((b.x() + b.width().min(120.0)) as f64, (b.y() + b.height()) as f64))
    }

    /// Text for the status bar: how much is here and how much of it is selected.
    pub fn summary(&self) -> (String, String) {
        let items = match (self.loading.get(), self.item_count()) {
            (true, 0) => "Loading…".to_string(),
            (_, n) => count_items(n as usize),
        };
        let shown = if self.filter_text.borrow().is_empty() { items } else { format!("{items} of {}", self.store.n_items()) };
        let selected = self.selected();
        let folders = selected.iter().filter(|e| e.is_dir).count();
        let bytes: u64 = selected.iter().filter(|e| !e.is_dir).map(|e| e.size_bytes).sum();
        let text = match selected.as_slice() {
            [] => String::new(),
            all if folders == all.len() => format!("{} selected", all.len()),
            all => format!("{} selected, {}", all.len(), crate::fs::format_bytes(bytes)),
        };
        (shown, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(text: &str, base: &Path) -> (Location, Vec<PathBuf>) {
        match resolve_target(text, base, Path::new("/nowhere/Trash")) {
            Ok(Target::Place(l, s)) => (l, s),
            Ok(Target::Address(a)) => panic!("{a}"),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn typed_text_finds_folders_files_archives_and_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(dir.join("sub dir")).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        std::fs::write(dir.join("b.zip"), "x").unwrap();
        let sub = Location::Dir(dir.join("sub dir"));

        assert_eq!(place("sub dir", &dir).0, sub);
        assert_eq!(place("sub dir/../sub dir/.", &dir).0, sub);
        assert_eq!(place(&format!("file://{}/sub%20dir", dir.display()), Path::new("/")).0, sub);
        assert_eq!(place("a.txt", &dir), (Location::Dir(dir.clone()), vec![dir.join("a.txt")]));
        let inside = Location::Archive { file: dir.join("b.zip"), inner: "one/two".into() };
        assert_eq!(place("b.zip/one/two", &dir).0, inside);
        assert_eq!(place("trash:///", &dir).0, Location::Trash);
        assert!(resolve_target("missing", &dir, &dir).is_err_and(|e| e.contains("does not exist")));
        assert!(matches!(resolve_target("sftp://host/x", &dir, &dir), Ok(Target::Address(a)) if a == "sftp://host/x"));
    }
}
