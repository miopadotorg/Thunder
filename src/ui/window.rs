// src/ui/window.rs — The main window: layout, the state of its commands, keys and events
use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{
    gdk, gio, glib, Align, Application, ApplicationWindow, Box as GtkBox, Button, EventControllerKey, GestureClick, HeaderBar,
    Label, MenuButton, Orientation, Overlay, Paned, Popover, ProgressBar, Revealer, ScrolledWindow, Window,
};

use crate::config::SessionState;
use crate::fs::scanner::query_disk_usage_sync;
use crate::fs::{format_bytes, SortOrder};
use crate::ui::action_bar::ActionBar;
use crate::ui::cells::Column;
use crate::ui::context::{AppContext, AppEvent};
use crate::ui::dialogs::{self, JobsPanel, Style};
use crate::ui::inspector::Inspector;
use crate::ui::jobs::Toast;
use crate::ui::keys::{candidates, Accel};
use crate::ui::location::Location;
use crate::ui::pane::{FilePane, PaneEvent, PaneSetup, Sort, ViewMode};
use crate::ui::shelf::Shelf;
use crate::ui::sidebar::{Sidebar, SidebarAction};
use crate::ui::terminal_drawer::TerminalDrawer;

/// What a new window shows.
pub enum Start {
    /// The tabs of the last session.
    Session,
    /// One tab for each location, with items to select in the first.
    At(Vec<Location>, Vec<PathBuf>),
}

pub struct WindowInner {
    pub ctx: AppContext,
    pub window: ApplicationWindow,
    /// Left and right. The second one is made when it is first needed.
    panes: [OnceCell<FilePane>; 2],
    active: Cell<usize>,
    split: Cell<bool>,
    panes_box: Paned,
    main_split: Paned,
    pub(super) sidebar: Rc<Sidebar>,
    pub(super) inspector: Inspector,
    pub(super) terminal: TerminalDrawer,
    shelf: Rc<Shelf>,
    pub(super) action_bar: ActionBar,
    vim_badge: Label,
    view_button: MenuButton,
    menu_button: MenuButton,
    jobs_button: MenuButton,
    jobs_panel: JobsPanel,
    status_selected: Label,
    status_disk: Label,
    status_job: GtkBox,
    status_job_label: Label,
    status_job_bar: ProgressBar,
    toast: Revealer,
    toast_label: Label,
    toast_undo: Button,
    toast_timer: RefCell<Option<glib::SourceId>>,
    disk_turn: Cell<u64>,
    save_timer: RefCell<Option<glib::SourceId>>,
    /// Whether this window's tabs are the ones that come back at the next start.
    pub keeps_session: bool,
    /// Set once nothing more has to be asked before closing.
    may_close: Cell<bool>,
}

#[derive(Clone, glib::Downgrade)]
pub struct ThunderWindow(pub(super) Rc<WindowInner>);

impl std::ops::Deref for ThunderWindow {
    type Target = WindowInner;
    fn deref(&self) -> &WindowInner {
        &self.0
    }
}

thread_local! {
    static WINDOWS: RefCell<Vec<std::rc::Weak<WindowInner>>> = const { RefCell::new(Vec::new()) };
}

/// All windows that are open, in the order they were opened.
pub fn windows() -> Vec<ThunderWindow> {
    WINDOWS.with_borrow_mut(|list| {
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(|w| w.upgrade().map(ThunderWindow)).filter(|w| !w.may_close.get()).collect()
    })
}

/// Reads the names used in thunder.toml and in commands.
pub fn parse_sort_column(name: &str) -> Option<Option<Column>> {
    Some(match name.to_ascii_lowercase().as_str() {
        "name" => None,
        "size" => Some(Column::Size),
        "date" | "modified" | "time" => Some(Column::Modified),
        "type" | "kind" => Some(Column::Type),
        other => Some(Column::ALL.into_iter().find(|c| c.id() == other)?),
    })
}

fn sort_from_session(s: &SessionState) -> Sort {
    let order = if s.sort_order.eq_ignore_ascii_case("desc") { SortOrder::Descending } else { SortOrder::Ascending };
    (parse_sort_column(&s.sort_column).flatten(), order)
}

fn locations(tabs: &[PathBuf], ctx: &AppContext) -> Vec<Location> {
    tabs.iter().map(|t| Location::from_path(t, ctx.home_trash())).collect()
}

/// A narrow line of text that gives way when there is little room.
fn status_label() -> Label {
    Label::builder().xalign(0.0).ellipsize(gtk4::pango::EllipsizeMode::Middle).build()
}

impl ThunderWindow {
    pub fn open(app: &Application, ctx: &AppContext, start: Start) -> Self {
        let session = ctx.session.borrow().clone();
        let window = ApplicationWindow::builder()
            .application(app)
            .title("Thunder")
            .icon_name("thunder-fm")
            .default_width(session.window_width)
            .default_height(session.window_height)
            .build();
        window.add_css_class("thunder-window");
        if session.maximized {
            window.maximize();
        }

        let (keeps_session, tabs, active_tab, select) = match start {
            Start::Session => (true, locations(&session.left_tabs, ctx), session.left_active_tab, Vec::new()),
            Start::At(tabs, select) => (false, tabs, 0, select),
        };

        let button = |icon: &str, tip: &str, action: &str| {
            let b = Button::from_icon_name(icon);
            b.set_tooltip_text(Some(&ctx.keys.tooltip(tip, action)));
            b.set_action_name(Some(&format!("win.{action}")));
            b.set_focus_on_click(false);
            b
        };

        // Title bar. What is shown has its name above the files, so there is none here.
        let header = HeaderBar::new();
        header.set_title_widget(Some(&GtkBox::new(Orientation::Horizontal, 0)));
        let nav = GtkBox::new(Orientation::Horizontal, 2);
        nav.append(&button("go-previous-symbolic", "Back", "back"));
        nav.append(&button("go-next-symbolic", "Forward", "forward"));
        nav.append(&button("go-up-symbolic", "Up", "up"));

        let vim_badge = Label::builder().label("VIM").css_classes(["thunder-vim-badge"]).valign(Align::Center).build();
        let menu_button = |label: &str| {
            // Without the arrow that GTK puts behind a label.
            MenuButton::builder().child(&Label::new(Some(label))).focus_on_click(false).build()
        };
        let jobs_button = menu_button("Operations");
        let jobs_panel = JobsPanel::new(ctx);
        let jobs_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .max_content_height(420)
            .child(&jobs_panel.widget)
            .build();
        jobs_button.set_popover(Some(&Popover::builder().child(&jobs_scroll).build()));
        let view_button = menu_button("View");
        view_button.set_menu_model(Some(&crate::ui::menu::view_menu(ctx)));
        let main_menu = menu_button("Menu");
        main_menu.set_tooltip_text(Some(&ctx.keys.tooltip("Main menu", "menu")));
        main_menu.set_menu_model(Some(&crate::ui::menu::main_menu(ctx)));
        // They open like the menus of a menu bar, below the start of the word.
        for menu in [&view_button, &main_menu, &jobs_button].into_iter().filter_map(|b| b.popover()) {
            menu.set_has_arrow(false);
            menu.set_halign(Align::Start);
        }
        let search = Button::with_label("Search");
        search.set_tooltip_text(Some(&ctx.keys.tooltip("Search in this folder and those below it", "search")));
        search.set_action_name(Some("win.search"));
        search.set_focus_on_click(false);
        let words = GtkBox::new(Orientation::Horizontal, 0);
        words.append(&view_button);
        words.append(&search);
        words.append(&main_menu);
        words.append(&jobs_button);
        words.append(&vim_badge);
        words.set_margin_start(8);
        nav.append(&words);
        header.pack_start(&nav);
        window.set_titlebar(Some(&header));

        // Commands for what is selected, and facts about it
        let status = GtkBox::new(Orientation::Horizontal, 14);
        status.add_css_class("thunder-actions");
        let action_bar = ActionBar::new(ctx);
        let (status_selected, status_disk) = (status_label(), status_label());
        status_selected.add_css_class("thunder-status-selected");
        status_disk.add_css_class("thunder-status");
        status_disk.set_ellipsize(gtk4::pango::EllipsizeMode::None);
        let status_job = GtkBox::new(Orientation::Horizontal, 8);
        let status_job_label = status_label();
        status_job_label.set_max_width_chars(44);
        let status_job_bar = ProgressBar::builder().valign(Align::Center).width_request(120).build();
        status_job_bar.add_css_class("thunder-bar");
        status_job.append(&status_job_label);
        status_job.append(&status_job_bar);
        status_job.set_visible(false);
        status.append(&action_bar.widget);
        status.append(&status_selected);
        status.append(&status_job);
        status.append(&status_disk);

        // Messages that go away by themselves
        let toast_box = GtkBox::new(Orientation::Horizontal, 10);
        toast_box.add_css_class("thunder-toast");
        let toast_label = Label::builder()
            .wrap(true)
            .natural_wrap_mode(gtk4::NaturalWrapMode::None)
            .max_width_chars(70)
            .xalign(0.0)
            .build();
        let toast_undo = Button::builder().label("Undo").focus_on_click(false).valign(Align::Center).build();
        let toast_close = Button::builder().icon_name("window-close-symbolic").has_frame(false).focus_on_click(false).build();
        toast_close.set_valign(Align::Center);
        toast_box.append(&toast_label);
        toast_box.append(&toast_undo);
        toast_box.append(&toast_close);
        let toast = Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::Crossfade)
            .halign(Align::Center)
            .valign(Align::End)
            .margin_bottom(14)
            .visible(false)
            .child(&toast_box)
            .build();
        toast.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });

        let paned = |orientation| {
            let p = Paned::new(orientation);
            p.set_hexpand(true);
            p.set_vexpand(true);
            p.set_shrink_start_child(false);
            p.set_shrink_end_child(false);
            p
        };
        let panes_box = paned(Orientation::Horizontal);
        let main_split = paned(Orientation::Horizontal);
        main_split.set_resize_start_child(false);
        main_split.set_position(session.sidebar_width);

        let me = Self(Rc::new_cyclic(|weak: &std::rc::Weak<WindowInner>| {
            let to_window = weak.clone();
            let sidebar = Sidebar::new(ctx, &session.sidebar_mode, session.show_hidden, move |a| {
                if let Some(w) = to_window.upgrade() {
                    Self(w).sidebar_action(a);
                }
            });
            let to_window = weak.clone();
            let terminal = TerminalDrawer::new(ctx, move |open| {
                if let Some(w) = to_window.upgrade().map(Self) {
                    w.set_state("terminal", &open.to_variant());
                    if !open {
                        w.pane().focus_files();
                    }
                }
            });
            let to_window = weak.clone();
            let shelf = Shelf::new(ctx, &window, move |path| {
                if let (Some(w), Some(dir)) = (to_window.upgrade().map(Self), path.parent()) {
                    w.pane().open_and_select(Location::Dir(dir.to_path_buf()), vec![path.clone()]);
                }
            });
            WindowInner {
                ctx: ctx.clone(),
                window: window.clone(),
                panes: Default::default(),
                active: Cell::new(0),
                split: Cell::new(false),
                panes_box,
                main_split,
                sidebar,
                inspector: Inspector::new(ctx),
                terminal,
                shelf,
                action_bar,
                vim_badge,
                view_button,
                menu_button: main_menu,
                jobs_button,
                jobs_panel,
                status_selected,
                status_disk,
                status_job,
                status_job_label,
                status_job_bar,
                toast,
                toast_label,
                toast_undo,
                toast_timer: RefCell::default(),
                disk_turn: Cell::new(0),
                save_timer: RefCell::default(),
                keeps_session,
                may_close: Cell::new(false),
            }
        }));

        // Files and preview, the terminal below them
        let files = Overlay::builder().child(&me.panes_box).hexpand(true).vexpand(true).build();
        files.add_overlay(&me.toast);
        let middle = GtkBox::new(Orientation::Horizontal, 0);
        middle.append(&files);
        middle.append(me.inspector.widget());
        let right = GtkBox::new(Orientation::Vertical, 0);
        right.append(&middle);
        right.append(me.terminal.widget());
        me.main_split.set_start_child(Some(&me.sidebar.widget));
        me.main_split.set_end_child(Some(&right));
        let outer = GtkBox::new(Orientation::Vertical, 0);
        outer.append(&me.main_split);
        outer.append(&me.shelf.widget);
        outer.append(&status);
        window.set_child(Some(&outer));

        me.sidebar.widget.set_visible(session.sidebar_visible);
        me.inspector.widget().set_visible(session.preview_visible);
        me.vim_badge.set_visible(session.vim_mode);
        me.add_pane(0, tabs, active_tab);
        me.add_actions(&session);
        me.connect_signals(&toast_close);

        WINDOWS.with_borrow_mut(|list| list.push(Rc::downgrade(&me.0)));
        // The window owns its parts until it is destroyed.
        let owner = RefCell::new(Some(me.clone()));
        window.connect_destroy(move |_| {
            if let Some(w) = owner.take() {
                w.closed();
            }
        });

        window.present();
        if !select.is_empty() {
            me.pane().select_when_there(select);
        }
        me.pane().start();
        if keeps_session && session.dual_pane_open {
            me.add_pane(1, locations(&session.right_tabs, ctx), session.right_active_tab);
            me.set_split(true);
            me.set_active(0);
        }
        me.pane().focus_files();
        me.jobs_changed();
        let notices = ctx.notices.take();
        if !notices.is_empty() {
            me.show_toast(&Toast { text: notices.join("\n"), undo: false });
        }
        me
    }

    fn add_pane(&self, side: usize, tabs: Vec<Location>, active: usize) {
        let s = self.ctx.session.borrow().clone();
        // The second pane looks like the first one.
        let (view, sort, icons, hidden_columns, show_hidden) = match self.panes[0].get() {
            Some(p) => (p.view_mode(), p.sort(), p.icon_sizes(), p.hidden_columns(), self.is_on("show-hidden")),
            None => {
                let icons = (s.icon_size_list, s.icon_size_grid);
                (ViewMode::from_id(&s.view_mode), sort_from_session(&s), icons, s.hidden_columns, s.show_hidden)
            }
        };
        let setup =
            PaneSetup { tabs, active, view, sort, show_hidden, icon_list: icons.0, icon_grid: icons.1, hidden_columns };
        let weak = Rc::downgrade(&self.0);
        let pane = FilePane::new(&self.ctx, setup, move |event| {
            if let Some(w) = weak.upgrade() {
                Self(w).pane_event(side, event);
            }
        });
        if side == 0 {
            self.panes_box.set_start_child(Some(&pane.widget));
        } else {
            self.panes_box.set_end_child(Some(&pane.widget));
        }
        if self.panes[side].set(pane).is_err() {
            unreachable!("each pane is made once");
        }
    }

    // -- Panes ----------------------------------------------------------------------------------

    /// The pane commands apply to.
    pub fn pane(&self) -> FilePane {
        self.panes[self.active.get()].get().expect("the active pane exists").clone()
    }

    pub fn other_pane(&self) -> Option<FilePane> {
        self.panes[1 - self.active.get()].get().filter(|_| self.split.get()).cloned()
    }

    pub fn is_split(&self) -> bool {
        self.split.get()
    }

    pub(super) fn all_panes(&self) -> impl Iterator<Item = &FilePane> {
        self.panes.iter().filter_map(OnceCell::get)
    }

    fn set_active(&self, side: usize) {
        if self.active.replace(side) == side && self.pane().widget.has_css_class("thunder-pane-active") {
            return;
        }
        self.mark_active();
        self.location_changed();
        self.view_changed();
    }

    fn mark_active(&self) {
        for (i, p) in self.panes.iter().enumerate() {
            let Some(p) = p.get() else { continue };
            if self.split.get() && i == self.active.get() {
                p.widget.add_css_class("thunder-pane-active");
            } else {
                p.widget.remove_css_class("thunder-pane-active");
            }
            if self.split.get() && i != self.active.get() {
                p.widget.add_css_class("thunder-pane-idle");
            } else {
                p.widget.remove_css_class("thunder-pane-idle");
            }
        }
    }

    pub fn switch_pane(&self) {
        if self.split.get() {
            self.set_active(1 - self.active.get());
            self.pane().focus_files();
        }
    }

    /// Shows both panes, or only the one in use.
    pub fn set_split(&self, split: bool) {
        self.set_state("split", &split.to_variant());
        if self.split.replace(split) == split {
            return;
        }
        let other = 1 - self.active.get();
        if split {
            let width = self.panes_box.width();
            if self.panes[other].get().is_none() {
                self.add_pane(other, vec![self.pane().location()], 0);
            }
            if let Some(p) = self.panes[other].get() {
                p.widget.set_visible(true);
                p.start();
            }
            if width > 0 {
                self.panes_box.set_position(width / 2);
            }
        } else if let Some(p) = self.panes[other].get() {
            p.widget.set_visible(false);
            p.suspend();
        }
        self.mark_active();
        self.update_actions();
        self.pane().focus_files();
        self.save_later();
    }

    fn pane_event(&self, side: usize, event: PaneEvent) {
        let Some(pane) = self.panes[side].get().cloned() else { return };
        let shown = side == self.active.get();
        match event {
            PaneEvent::Activated => self.set_active(side),
            PaneEvent::Location if shown => self.location_changed(),
            PaneEvent::Contents if shown => self.contents_changed(),
            PaneEvent::View if shown => self.view_changed(),
            PaneEvent::Location | PaneEvent::Contents | PaneEvent::View => {}
            PaneEvent::Folders => {
                if let Location::Dir(dir) = pane.location() {
                    self.sidebar.dir_changed(&dir);
                }
            }
            PaneEvent::Open(entries) => self.open_entries(entries),
            PaneEvent::OpenInTab(l) => pane.new_tab(l, false),
            PaneEvent::Menu { x, y } => self.show_menu(x, y),
            PaneEvent::Command(text) => self.run_command(&text),
            PaneEvent::Address(uri) => self.open_address(uri),
            PaneEvent::Zoom(step) => pane.zoom(step),
        }
    }

    fn sidebar_action(&self, action: SidebarAction) {
        match action {
            SidebarAction::Open(l) => {
                let pane = self.pane();
                match l {
                    // Checked first, as the folder of a bookmark may be gone.
                    Location::Dir(dir) => pane.go_path(&dir),
                    other => pane.open(other),
                }
                pane.focus_files();
            }
            SidebarAction::OpenInTab(l) => self.pane().new_tab(l, true),
            SidebarAction::OpenInWindow(l) => self.new_window(vec![l], Vec::new()),
            SidebarAction::Properties(path) => self.show_properties_of(path),
        }
    }

    // -- What is shown --------------------------------------------------------------------------

    fn location_changed(&self) {
        let l = self.pane().location();
        let title = l.title();
        self.window.set_title(Some(&format!("{title} — Thunder")));
        self.sidebar.set_active(&l);
        self.terminal.sync_dir(&l.nearest_folder());
        self.contents_changed();
        self.update_disk_usage();
        self.save_later();
    }

    fn contents_changed(&self) {
        let pane = self.pane();
        self.status_selected.set_text(&pane.summary().1);
        self.update_actions();
        self.update_inspector();
    }

    pub(super) fn update_inspector(&self) {
        if self.inspector.widget().get_visible() {
            let pane = self.pane();
            self.inspector.show(pane.selected(), pane.location(), pane.item_count());
        }
    }

    fn view_changed(&self) {
        let pane = self.pane();
        for mode in [ViewMode::List, ViewMode::Grid, ViewMode::Compact] {
            self.set_state(&format!("view-{}", mode.id()), &(mode == pane.view_mode()).to_variant());
        }
        let (column, order) = pane.sort();
        self.set_state("sort-by", &column.map_or("name", Column::id).to_variant());
        self.set_state("sort-descending", &(order == SortOrder::Descending).to_variant());
        self.save_later();
    }

    fn update_disk_usage(&self) {
        let dir = self.pane().location().nearest_folder();
        let turn = self.disk_turn.get() + 1;
        self.disk_turn.set(turn);
        let me = self.clone();
        glib::spawn_future_local(async move {
            let usage = me.ctx.blocking(move || query_disk_usage_sync(&dir).ok()).await.flatten();
            // The answer for a slow server may arrive after that for the next folder.
            if me.disk_turn.get() == turn {
                let free = usage.as_ref().map(|u| format!("{} free", format_bytes(u.available_bytes)));
                me.status_disk.set_text(&free.unwrap_or_default());
                me.sidebar.update_disk_usage(usage);
            }
        });
    }

    fn app_event(&self, event: &AppEvent) {
        self.all_panes().for_each(|p| p.app_event(event));
        self.sidebar.app_event(event);
        match event {
            AppEvent::Jobs => self.jobs_changed(),
            AppEvent::Shelf | AppEvent::Icons | AppEvent::FolderColors => {
                self.shelf.update();
                self.update_actions();
                self.save_later();
            }
            AppEvent::DirDirty(_) | AppEvent::Devices => self.update_disk_usage(),
            _ => {}
        }
    }

    fn jobs_changed(&self) {
        self.jobs_panel.update();
        let jobs = self.ctx.jobs.list();
        let running: Vec<_> = jobs.iter().filter(|j| !j.status.is_finished()).collect();
        self.status_job.set_visible(!running.is_empty());
        self.jobs_button.set_visible(!jobs.is_empty());
        self.update_actions();
        if running.is_empty() {
            self.jobs_button.remove_css_class("thunder-busy");
        } else {
            self.jobs_button.add_css_class("thunder-busy");
        }
        let Some(first) = running.first() else { return };
        let text = if running.len() == 1 { first.label.clone() } else { format!("{} operations", running.len()) };
        self.status_job_label.set_text(&text);
        let known: Vec<f64> = running.iter().filter_map(|j| dialogs::progress(j)).collect();
        if known.is_empty() {
            self.status_job_bar.pulse();
        } else {
            self.status_job_bar.set_fraction(known.iter().sum::<f64>() / known.len() as f64);
        }
    }

    /// Whether this is the window in use, or the one below the dialog in use.
    fn is_in_front(&self) -> bool {
        let mut top = self.ctx.jobs.active_window();
        while let Some(w) = top {
            if w == *self.window.upcast_ref::<Window>() {
                return true;
            }
            top = w.transient_for();
        }
        false
    }

    pub fn show_toast(&self, toast: &Toast) {
        if let Some(t) = self.toast_timer.take() {
            t.remove();
        }
        self.toast_label.set_text(&toast.text);
        self.toast_undo.set_visible(toast.undo);
        self.toast.set_visible(true);
        self.toast.set_reveal_child(true);
        let secs = if toast.undo { 8 } else { 4 + (toast.text.chars().count() as u64 / 30).min(8) };
        let weak = Rc::downgrade(&self.0);
        self.toast_timer.replace(Some(glib::timeout_add_local_once(Duration::from_secs(secs), move || {
            if let Some(w) = weak.upgrade() {
                w.toast_timer.take();
                w.toast.set_reveal_child(false);
            }
        })));
    }

    fn hide_toast(&self) {
        if let Some(t) = self.toast_timer.take() {
            t.remove();
        }
        self.toast.set_reveal_child(false);
    }

    pub fn toast(&self, text: &str) {
        self.show_toast(&Toast { text: text.to_string(), undo: false });
    }

    pub fn as_window(&self) -> &Window {
        self.window.upcast_ref()
    }

    pub(super) fn open_menu(&self) {
        self.menu_button.popup();
    }

    /// Opens the settings for the look below the button of the view menu.
    pub(super) fn open_appearance(&self) {
        let pop = crate::ui::appearance::popover(&self.ctx);
        pop.set_parent(&self.view_button);
        pop.set_has_arrow(false);
        pop.set_halign(Align::Start);
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    pub(super) fn set_vim(&self, on: bool) {
        self.vim_badge.set_visible(on);
    }

    // -- Actions --------------------------------------------------------------------------------

    pub(super) fn action(&self, name: &str) -> Option<gio::SimpleAction> {
        self.window.lookup_action(name).and_downcast()
    }

    pub(super) fn is_on(&self, name: &str) -> bool {
        self.action(name).and_then(|a| a.state()).and_then(|s| s.get()).unwrap_or(false)
    }

    pub(super) fn set_state(&self, name: &str, state: &glib::Variant) {
        if let Some(a) = self.action(name) {
            a.set_state(state);
        }
    }

    // -- Signals --------------------------------------------------------------------------------

    fn connect_signals(&self, toast_close: &Button) {
        let weak = Rc::downgrade(&self.0);
        self.ctx.events.connect(move |e| match weak.upgrade() {
            Some(w) => {
                Self(w).app_event(e);
                true
            }
            None => false,
        });
        let weak = Rc::downgrade(&self.0);
        self.ctx.jobs.toasts.connect(move |t| match weak.upgrade().map(Self) {
            Some(w) => {
                if w.is_in_front() {
                    w.show_toast(t);
                }
                true
            }
            None => false,
        });
        self.toast_undo.connect_clicked(glib::clone!(
            #[weak(rename_to = me)]
            self,
            move |_| {
                me.hide_toast();
                me.undo(false);
            }
        ));
        toast_close.connect_clicked(glib::clone!(
            #[weak(rename_to = me)]
            self,
            move |_| me.hide_toast()
        ));

        let keys = EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = me)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |ctl, key, code, mods| if me.key_pressed(&candidates(ctl, key, code, mods), key, mods) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        ));
        self.window.add_controller(keys);

        // The back and forward buttons many mice have
        let mouse = GestureClick::builder().button(0).propagation_phase(gtk4::PropagationPhase::Capture).build();
        mouse.connect_pressed(glib::clone!(
            #[weak(rename_to = me)]
            self,
            move |g, _, _, _| {
                let forward = match g.current_button() {
                    8 => false,
                    9 => true,
                    _ => return,
                };
                g.set_state(gtk4::EventSequenceState::Claimed);
                me.pane().go_back(forward);
            }
        ));
        self.window.add_controller(mouse);

        self.window.connect_close_request(glib::clone!(
            #[weak(rename_to = me)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_| {
                if me.may_close.get() || !me.must_ask() {
                    me.save_session();
                    return glib::Propagation::Proceed;
                }
                glib::spawn_future_local(async move {
                    if me.ask_close().await {
                        me.close_now();
                    }
                });
                glib::Propagation::Stop
            }
        ));
    }

    /// Handles a key press; returns false if the focused widget should get it.
    fn key_pressed(&self, accels: &[Accel], key: gdk::Key, mods: gdk::ModifierType) -> bool {
        let pane = self.pane();
        let focus = gtk4::prelude::GtkWindowExt::focus(&self.window);
        let typing = focus.as_ref().is_some_and(|f| {
            f.downcast_ref::<gtk4::Text>().is_some_and(|t| t.is_editable())
                || f.downcast_ref::<gtk4::TextView>().is_some_and(|t| t.is_editable())
        });
        let in_files = focus.is_none() || pane.has_focus();
        let command = mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK);
        let typed = key.to_unicode().filter(|c| !c.is_control() && !command && in_files);

        if key == gdk::Key::Escape && !command && in_files {
            if pane.filter_is_open() {
                pane.close_filter();
            } else if !pane.selected().is_empty() {
                pane.select_none();
            } else {
                self.hide_toast();
            }
            return true;
        }
        // A space may be part of a name that is being typed.
        if typed == Some(' ') && !self.is_on("vim-mode") && pane.type_ahead(' ') {
            return true;
        }
        for accel in accels {
            if (typing && accel.edits_text()) || (accel.is_plain() && !in_files) {
                continue;
            }
            if let Some(command) = self.ctx.keys.command(*accel) {
                // With one pane, Tab goes from one part of the window to the next as usual.
                if command == "switch-pane" && !self.split.get() {
                    return false;
                }
                self.run_action(command);
                return true;
            }
            if let Some(n) = (1..=9).find(|n| Accel::parse(&format!("Alt+{n}")) == Some(*accel)) {
                pane.switch_tab(n - 1);
                return true;
            }
            let own = self.ctx.actions.borrow().iter().find(|a| {
                a.shortcut.as_deref().and_then(Accel::parse) == Some(*accel)
            }).map(|a| a.id.clone());
            if let Some(id) = own {
                self.run_custom(&id);
                return true;
            }
        }
        match typed {
            Some(c) if self.is_on("vim-mode") => self.vim_key(c),
            Some(c @ ('/' | '~' | ':')) => {
                pane.edit_path(Some(&c.to_string()));
                true
            }
            Some(c) => pane.type_ahead(c),
            None => false,
        }
    }

    fn vim_key(&self, c: char) -> bool {
        let pane = self.pane();
        let list = pane.view_mode() == ViewMode::List;
        match c {
            'j' => pane.move_cursor(0, 1),
            'k' => pane.move_cursor(0, -1),
            'h' if list => pane.go_up(),
            'l' if list => self.open_entries(pane.cursor().and_then(|i| pane.entry_at(i)).into_iter().collect()),
            'h' => pane.move_cursor(-1, 0),
            'l' => pane.move_cursor(1, 0),
            'g' => pane.cursor_to_edge(false),
            'G' => pane.cursor_to_edge(true),
            '/' => pane.open_filter(false),
            '~' | ':' => pane.edit_path(Some(&c.to_string())),
            _ => return false,
        }
        true
    }

    /// Runs a command chosen with the keyboard, and says why if it is not possible here.
    pub(super) fn run_action(&self, name: &str) {
        let Some(action) = self.action(name) else { return };
        if action.is_enabled() {
            action.activate(None);
            return;
        }
        if let Some(reason) = self.why_not(name) {
            self.toast(reason);
        }
    }

    // -- Session and closing --------------------------------------------------------------------

    /// Puts what this window shows into the session.
    pub(super) fn update_session(&self) {
        let mut s = self.ctx.session.borrow_mut();
        let pane = self.pane();
        if self.keeps_session {
            let first = if self.split.get() { 0 } else { self.active.get() };
            if let Some(p) = self.panes[first].get() {
                (s.left_tabs, s.left_active_tab) = p.stored_tabs();
            }
            if let Some(p) = self.panes[1 - first].get() {
                (s.right_tabs, s.right_active_tab) = p.stored_tabs();
            }
            s.dual_pane_open = self.split.get();
        }
        s.view_mode = pane.view_mode().id().into();
        let (column, order) = pane.sort();
        s.sort_column = column.map_or("name", Column::id).into();
        s.sort_order = if order == SortOrder::Descending { "desc" } else { "asc" }.into();
        (s.icon_size_list, s.icon_size_grid) = pane.icon_sizes();
        s.hidden_columns = pane.hidden_columns();
        s.show_hidden = self.is_on("show-hidden");
        s.vim_mode = self.is_on("vim-mode");
        s.sidebar_visible = self.sidebar.widget.get_visible();
        s.sidebar_mode = self.sidebar.mode().into();
        s.preview_visible = self.inspector.widget().get_visible();
        s.maximized = self.window.is_maximized();
        if s.sidebar_visible && self.main_split.position() > 0 {
            s.sidebar_width = self.main_split.position();
        }
        // This is the size the window has when it is not maximized.
        let (w, h) = self.window.default_size();
        if w > 0 && h > 0 {
            (s.window_width, s.window_height) = (w, h);
        }
    }

    pub fn save_session(&self) {
        if let Some(timer) = self.save_timer.take() {
            timer.remove();
        }
        self.update_session();
        let saved = self.ctx.session.borrow().save(&self.ctx.xdg);
        if let Err(e) = saved {
            eprintln!("thunder-fm: could not save the session: {e}");
        }
    }

    /// Saves soon, so that little is lost when the computer is turned off.
    pub(super) fn save_later(&self) {
        if self.save_timer.borrow().is_some() || !self.window.is_mapped() {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        self.save_timer.replace(Some(glib::timeout_add_seconds_local_once(3, move || {
            let Some(me) = weak.upgrade().map(Self) else { return };
            me.save_timer.take();
            me.update_session();
            let (session, xdg) = (me.ctx.session.borrow().clone(), me.ctx.xdg.clone());
            me.ctx.runtime.spawn_save(move || {
                let _ = session.save(&xdg);
            });
        })));
    }

    fn is_last_window(&self) -> bool {
        self.window.application().is_none_or(|a| a.windows().iter().filter(|w| w.is::<ApplicationWindow>()).count() < 2)
    }

    fn must_ask(&self) -> bool {
        self.terminal.is_busy() || (self.is_last_window() && self.ctx.jobs.running() > 0)
    }

    async fn ask_close(&self) -> bool {
        let parent = Some(self.as_window());
        if self.terminal.is_busy() {
            let text = "It will be stopped when the window closes.";
            if !dialogs::confirm(parent, "A program is running in the terminal", text, "Close Anyway", Style::Destructive).await {
                return false;
            }
        }
        !self.is_last_window() || self.ask_about_jobs().await
    }

    /// Asks what happens to file operations when the last window closes.
    pub(super) async fn ask_about_jobs(&self) -> bool {
        if self.ctx.jobs.running() == 0 {
            return true;
        }
        let buttons = [("Stop Them", Style::Destructive), ("Continue in Background", Style::Suggested)];
        let text = "Files are still being copied, moved or deleted.";
        match dialogs::choose(Some(self.as_window()), "Operations are in progress", text, &buttons).await {
            None => false,
            Some(0) => {
                self.ctx.runtime.ops.cancel_all();
                // Leave no half-written files behind.
                for _ in 0..60 {
                    if self.ctx.jobs.running() == 0 {
                        break;
                    }
                    glib::timeout_future(Duration::from_millis(50)).await;
                }
                self.ctx.jobs.set_quitting();
                true
            }
            Some(_) => true,
        }
    }

    pub fn close_now(&self) {
        self.may_close.set(true);
        self.window.close();
    }

    fn closed(&self) {
        self.may_close.set(true);
        for t in [&self.toast_timer, &self.save_timer] {
            if let Some(t) = t.take() {
                t.remove();
            }
        }
        self.all_panes().for_each(FilePane::suspend);
        self.inspector.stop();
    }
}
