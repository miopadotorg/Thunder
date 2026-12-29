// src/ui/window.rs — Main Thunder File Manager window assembling dual-pane, adaptive sidebar,
// live glass transparency controls, preview inspector, terminal drawer, status bar & shortcuts.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CssProvider, DropDown,
    EventControllerKey, HeaderBar, Label, MenuButton, Orientation, Paned, Popover, Scale,
    StringList, Switch, ToggleButton,
};

use crate::config::actions::{load_actions, CustomAction};
use crate::config::folder_colors::{FolderColorStore, FOLDER_SWATCHES};
use crate::config::{load_bookmarks, AppConfig, SessionState, XdgPaths};
use crate::fs::ops::{FileOpKind, JobProgress, JobStatus, OpsEvent};
use crate::fs::{format_bytes, SortColumn, SortOrder};
use crate::runtime::RuntimeHub;
use crate::ui::dialogs::{
    open_bulk_renamer, open_conflict_dialog, open_connect_server_dialog,
    open_custom_actions_dialog, open_shortcuts_dialog, open_text_prompt, rebuild_jobs_popover,
};
use crate::ui::inspector::{InspectorAction, PreviewInspector};
use crate::ui::pane::{FilePane, PaneSignal};
use crate::ui::sidebar::{Sidebar, SidebarAction};
use crate::ui::terminal_drawer::TerminalDrawer;
use crate::ui::{make_swatch_button, build_theme_css, FolderIconCache, ThemeOptions, ACCENT_SWATCHES};

#[derive(Clone, Default)]
struct ClipboardState {
    paths: Vec<PathBuf>,
    cut: bool,
}

#[derive(Clone)]
pub struct ThunderWindow {
    pub window: ApplicationWindow,
    left_pane: FilePane,
    right_pane: FilePane,
    main_split: Paned,
    panes_box: Paned,
    active_is_right: Rc<Cell<bool>>,
    sidebar: Sidebar,
    inspector: PreviewInspector,
    terminal: TerminalDrawer,
    vim_mode: Rc<Cell<bool>>,
    vim_badge: Label,
    window_opacity: Rc<Cell<f64>>,
    glass_theme: Rc<RefCell<String>>,
    accent_color: Rc<RefCell<String>>,
    corner_radius: Rc<Cell<u32>>,
    font_size: Rc<Cell<u32>>,
    alternating_rows: Rc<Cell<bool>>,
    default_folder_color: Rc<RefCell<String>>,
    compact_rows: Rc<Cell<bool>>,
    icon_cache: FolderIconCache,
    css_provider: CssProvider,
    status_items: Label,
    status_selection: Label,
    status_disk: Label,
    status_jobs: Label,
    toast_lbl: Label,
    jobs_popover: Popover,
    jobs_map: Rc<RefCell<HashMap<u64, JobProgress>>>,
    clipboard: Rc<RefCell<ClipboardState>>,
    runtime: RuntimeHub,
    xdg: XdgPaths,
    actions: Rc<RefCell<Vec<CustomAction>>>,
}

impl ThunderWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        app: &Application,
        cfg: AppConfig,
        session: SessionState,
        xdg: XdgPaths,
        runtime: RuntimeHub,
        folder_colors: FolderColorStore,
        css_provider: CssProvider,
    ) -> Self {
        let window = ApplicationWindow::builder()
            .application(app)
            .title("Thunder File Manager")
            .default_width(session.window_width.max(820))
            .default_height(session.window_height.max(520))
            .build();
        window.add_css_class("thunder-window");

        let actions = Rc::new(RefCell::new(load_actions(&xdg)));
        let bookmarks = load_bookmarks(&xdg);
        let jobs_map: Rc<RefCell<HashMap<u64, JobProgress>>> = Rc::new(RefCell::new(HashMap::new()));
        let clipboard = Rc::new(RefCell::new(ClipboardState::default()));
        let active_is_right = Rc::new(Cell::new(false));
        let vim_mode = Rc::new(Cell::new(session.vim_mode));
        let window_opacity = Rc::new(Cell::new(session.window_opacity.clamp(0.45, 1.0)));
        let glass_theme = Rc::new(RefCell::new(session.glass_theme.clone()));
        let accent_color = Rc::new(RefCell::new(session.accent_color.clone()));
        let corner_radius = Rc::new(Cell::new(session.corner_radius.clamp(0, 14)));
        let font_size = Rc::new(Cell::new(session.font_size.clamp(11, 16)));
        let alternating_rows = Rc::new(Cell::new(session.alternating_rows));
        let default_folder_color = Rc::new(RefCell::new(session.default_folder_color.clone()));
        let compact_rows = Rc::new(Cell::new(session.compact_rows));
        let icon_cache = FolderIconCache::new();

        // HeaderBar
        let header = HeaderBar::new();
        header.add_css_class("thunder-header");

        let sidebar_btn = ToggleButton::new();
        sidebar_btn.set_icon_name("sidebar-show-symbolic");
        sidebar_btn.set_active(session.sidebar_visible);
        sidebar_btn.set_tooltip_text(Some("Toggle Sidebar (F9)"));

        let back_btn = Button::from_icon_name("go-previous-symbolic");
        back_btn.set_tooltip_text(Some("Back (Alt+Left)"));
        let fwd_btn = Button::from_icon_name("go-next-symbolic");
        fwd_btn.set_tooltip_text(Some("Forward (Alt+Right)"));
        let up_btn = Button::from_icon_name("go-up-symbolic");
        up_btn.set_tooltip_text(Some("Parent Folder (Alt+Up / Backspace)"));
        let mkdir_btn = Button::from_icon_name("folder-new-symbolic");
        mkdir_btn.set_tooltip_text(Some("New Folder (Ctrl+Shift+N)"));

        let nav_group = GtkBox::new(Orientation::Horizontal, 2);
        nav_group.append(&sidebar_btn);
        nav_group.append(&back_btn);
        nav_group.append(&fwd_btn);
        nav_group.append(&up_btn);
        nav_group.append(&mkdir_btn);
        header.pack_start(&nav_group);

        let view_list_btn = ToggleButton::new();
        view_list_btn.set_icon_name("view-list-symbolic");
        view_list_btn.set_tooltip_text(Some("List View"));
        let view_grid_btn = ToggleButton::new();
        view_grid_btn.set_icon_name("view-grid-symbolic");
        view_grid_btn.set_tooltip_text(Some("Grid View"));
        view_grid_btn.set_group(Some(&view_list_btn));
        if session.view_mode == "grid" {
            view_grid_btn.set_active(true);
        } else {
            view_list_btn.set_active(true);
        }

        let split_btn = ToggleButton::new();
        split_btn.set_icon_name("view-dual-symbolic");
        split_btn.set_active(session.dual_pane_open);
        split_btn.set_tooltip_text(Some("Toggle Dual Pane (F3)"));

        let preview_btn = ToggleButton::new();
        preview_btn.set_icon_name("view-reveal-symbolic");
        preview_btn.set_active(session.preview_visible);
        preview_btn.set_tooltip_text(Some("Toggle Quick-Look Inspector (Space)"));

        let term_btn = Button::from_icon_name("utilities-terminal-symbolic");
        term_btn.set_tooltip_text(Some("Toggle Terminal Drawer (F4)"));

        let rename_btn = Button::from_icon_name("document-edit-symbolic");
        rename_btn.set_tooltip_text(Some("Rename / Bulk Renamer (F2 / Ctrl+R)"));

        let bm_btn = Button::from_icon_name("bookmark-new-symbolic");
        bm_btn.set_tooltip_text(Some("Bookmark Current Folder (Ctrl+D)"));

        let jobs_popover = Popover::new();
        let jobs_btn = MenuButton::builder()
            .icon_name("emblem-synchronizing-symbolic")
            .popover(&jobs_popover)
            .tooltip_text("Background File Jobs")
            .build();

        let appearance_popover = Popover::new();
        let appearance_btn = MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .popover(&appearance_popover)
            .tooltip_text("Glass Transparency, Theme & Preferences")
            .build();

        let vim_badge = Label::new(Some("VIM"));
        vim_badge.add_css_class("thunder-vim-badge");
        vim_badge.set_visible(session.vim_mode);

        let right_group = GtkBox::new(Orientation::Horizontal, 4);
        right_group.append(&vim_badge);
        right_group.append(&view_list_btn);
        right_group.append(&view_grid_btn);
        right_group.append(&split_btn);
        right_group.append(&preview_btn);
        right_group.append(&term_btn);
        right_group.append(&rename_btn);
        right_group.append(&bm_btn);
        right_group.append(&jobs_btn);
        right_group.append(&appearance_btn);
        header.pack_end(&right_group);

        window.set_titlebar(Some(&header));

        // Layout shell
        let outer_v = GtkBox::new(Orientation::Vertical, 0);
        let main_split = Paned::new(Orientation::Horizontal);
        main_split.set_hexpand(true);
        main_split.set_vexpand(true);
        main_split.set_position(session.sidebar_width.clamp(180, 460));
        main_split.set_resize_start_child(false);
        main_split.set_shrink_start_child(false);
        main_split.set_resize_end_child(true);
        main_split.set_shrink_end_child(false);

        let self_holder: Rc<RefCell<Option<ThunderWindow>>> = Rc::new(RefCell::new(None));

        let sidebar = Sidebar::new(
            bookmarks,
            &session.sidebar_mode,
            session.show_hidden,
            xdg.clone(),
            runtime.clone(),
            folder_colors.clone(),
            default_folder_color.clone(),
            icon_cache.clone(),
            {
                let h = self_holder.clone();
                move |act| {
                    let Some(tw) = h.borrow().clone() else {
                        return;
                    };
                    match act {
                        SidebarAction::Navigate(path) => {
                            tw.active_pane().navigate_to(path, true);
                        }
                        SidebarAction::OpenInNewTab(path) => {
                            tw.active_pane().open_new_tab(path);
                        }
                        SidebarAction::CopyPath(p) => {
                            let s = p.display().to_string();
                            if let Some(display) = gdk::Display::default() {
                                display.clipboard().set_text(&s);
                            }
                            tw.set_toast(&format!("Copied path: {s}"));
                        }
                        SidebarAction::ConnectServer => {
                            tw.open_connect_server();
                        }
                        SidebarAction::FolderColorsChanged => {
                            tw.refresh_all_folder_colors();
                        }
                    }
                }
            },
        );
        sidebar.widget.set_visible(session.sidebar_visible);

        let inspector = PreviewInspector::new(
            session.preview_visible,
            runtime.clone(),
            folder_colors.clone(),
            default_folder_color.clone(),
            icon_cache.clone(),
            {
            let h = self_holder.clone();
            move |act| {
                let Some(tw) = h.borrow().clone() else {
                    return;
                };
                match act {
                    InspectorAction::Open(e) => {
                        if e.is_dir {
                            tw.active_pane().navigate_to(e.path, true);
                        } else {
                            let p = e.path;
                            tw.runtime.spawn(async move {
                                let _ = tokio::process::Command::new("xdg-open").arg(&p).spawn();
                            });
                        }
                    }
                    InspectorAction::Rename(e) => tw.prompt_rename_single(e),
                    InspectorAction::Trash(targets) => {
                        tw.runtime.ops.submit(FileOpKind::Trash {
                            targets,
                            trash_root: tw.xdg.trash_dir.clone(),
                        });
                    }
                    InspectorAction::CopyPath(p) => {
                        let s = p.display().to_string();
                        if let Some(display) = gdk::Display::default() {
                            display.clipboard().set_text(&s);
                        }
                        tw.set_toast(&format!("Copied path: {s}"));
                    }
                }
            }
        });

        let sort_col = match session.sort_column.as_str() {
            "size" => SortColumn::Size,
            "modified" | "date" => SortColumn::Modified,
            "kind" | "type" => SortColumn::Kind,
            _ => SortColumn::Name,
        };
        let sort_order = if session.sort_order == "desc" {
            SortOrder::Descending
        } else {
            SortOrder::Ascending
        };

        let make_pane_cb = |is_right: bool| {
            let h = self_holder.clone();
            move |sig: PaneSignal| {
                let Some(tw) = h.borrow().clone() else {
                    return;
                };
                match sig {
                    PaneSignal::Focused => tw.set_active_pane(is_right),
                    PaneSignal::StateChanged => tw.update_status_bar(),
                    PaneSignal::PathChanged(p) => {
                        if tw.active_is_right.get() == is_right || !tw.right_pane.widget.is_visible()
                        {
                            tw.sidebar.sync_active_path(&p);
                            if tw.inspector.is_visible() {
                                tw.inspector.inspect_dir(
                                    &p,
                                    tw.active_pane().item_count(),
                                    tw.active_pane().disk_usage(),
                                );
                            }
                        }
                        tw.update_status_bar();
                    }
                    PaneSignal::SelectionChanged(entries) => {
                        if (tw.active_is_right.get() == is_right || !tw.right_pane.widget.is_visible())
                            && tw.inspector.is_visible()
                        {
                            tw.inspector.inspect_selection(
                                &entries,
                                &tw.active_pane().current_dir(),
                                tw.active_pane().item_count(),
                                tw.active_pane().disk_usage(),
                            );
                        }
                    }
                    PaneSignal::DispatchCommand(cmd) => tw.execute_palette_command(&cmd),
                    PaneSignal::ClipboardSet { paths, cut } => {
                        let count = paths.len();
                        *tw.clipboard.borrow_mut() = ClipboardState { paths, cut };
                        tw.set_toast(&format!(
                            "{} {count} item(s)",
                            if cut { "Cut" } else { "Copied" }
                        ));
                    }
                    PaneSignal::ClipboardPaste { dest_dir } => tw.paste_into(dest_dir),
                    PaneSignal::FolderColorsChanged => tw.refresh_all_folder_colors(),
                    PaneSignal::Toast(msg) => tw.set_toast(&msg),
                }
            }
        };

        let left_pane = FilePane::new(
            session.left_tabs.clone(),
            session.left_active_tab,
            session.show_hidden,
            &session.view_mode,
            sort_col,
            sort_order,
            cfg.folders_first,
            runtime.clone(),
            actions.clone(),
            xdg.clone(),
            folder_colors.clone(),
            default_folder_color.clone(),
            icon_cache.clone(),
            make_pane_cb(false),
        );
        let right_pane = FilePane::new(
            session.right_tabs.clone(),
            session.right_active_tab,
            session.show_hidden,
            &session.view_mode,
            sort_col,
            sort_order,
            cfg.folders_first,
            runtime.clone(),
            actions.clone(),
            xdg.clone(),
            folder_colors,
            default_folder_color.clone(),
            icon_cache.clone(),
            make_pane_cb(true),
        );
        left_pane.set_active_style(session.dual_pane_open);
        right_pane.widget.set_visible(session.dual_pane_open);

        let panes_box = Paned::new(Orientation::Horizontal);
        panes_box.set_hexpand(true);
        panes_box.set_vexpand(true);
        panes_box.set_resize_start_child(true);
        panes_box.set_resize_end_child(true);
        panes_box.set_shrink_start_child(false);
        panes_box.set_shrink_end_child(false);
        panes_box.set_start_child(Some(&left_pane.widget));
        panes_box.set_end_child(Some(&right_pane.widget));
        panes_box.set_position((session.window_width - session.sidebar_width).max(400) / 2);

        let center_row = GtkBox::new(Orientation::Horizontal, 0);
        center_row.set_hexpand(true);
        center_row.set_vexpand(true);
        center_row.append(&panes_box);
        center_row.append(&inspector.widget);

        let right_col = GtkBox::new(Orientation::Vertical, 0);
        right_col.set_hexpand(true);
        right_col.set_vexpand(true);

        let terminal = TerminalDrawer::new(cfg.terminal_shell.clone(), runtime.clone());
        right_col.append(&center_row);
        right_col.append(&terminal.widget);

        main_split.set_start_child(Some(&sidebar.widget));
        main_split.set_end_child(Some(&right_col));
        outer_v.append(&main_split);

        // Context-aware StatusBar
        let status_bar = GtkBox::new(Orientation::Horizontal, 14);
        status_bar.add_css_class("thunder-statusbar");
        let status_items = Label::new(Some("0 items"));
        let status_selection = Label::new(None);
        let toast_lbl = Label::new(None);
        toast_lbl.set_hexpand(true);
        toast_lbl.set_xalign(0.5);
        toast_lbl.add_css_class("dim-label");
        let status_jobs = Label::new(None);
        let status_disk = Label::new(Some("Free: —"));

        status_bar.append(&status_items);
        status_bar.append(&status_selection);
        status_bar.append(&toast_lbl);
        status_bar.append(&status_jobs);
        status_bar.append(&status_disk);
        outer_v.append(&status_bar);

        window.set_child(Some(&outer_v));

        let tw = Self {
            window: window.clone(),
            left_pane,
            right_pane,
            main_split,
            panes_box,
            active_is_right,
            sidebar,
            inspector,
            terminal,
            vim_mode,
            vim_badge,
            window_opacity,
            glass_theme,
            accent_color,
            corner_radius,
            font_size,
            alternating_rows,
            default_folder_color,
            compact_rows,
            icon_cache,
            css_provider,
            status_items,
            status_selection,
            status_disk,
            status_jobs,
            toast_lbl,
            jobs_popover,
            jobs_map,
            clipboard,
            runtime,
            xdg,
            actions,
        };
        *self_holder.borrow_mut() = Some(tw.clone());

        // Populate Appearance & Preferences Popover
        tw.build_appearance_popover(&appearance_popover);

        // Header button handlers
        {
            let t = tw.clone();
            sidebar_btn.connect_toggled(move |b| t.sidebar.widget.set_visible(b.is_active()));
        }
        {
            let t = tw.clone();
            back_btn.connect_clicked(move |_| t.active_pane().go_back());
        }
        {
            let t = tw.clone();
            fwd_btn.connect_clicked(move |_| t.active_pane().go_forward());
        }
        {
            let t = tw.clone();
            up_btn.connect_clicked(move |_| t.active_pane().go_up());
        }
        {
            let t = tw.clone();
            mkdir_btn.connect_clicked(move |_| t.prompt_new_folder());
        }
        {
            let t = tw.clone();
            view_list_btn.connect_toggled(move |b| {
                if b.is_active() {
                    t.left_pane.set_view_mode("list");
                    t.right_pane.set_view_mode("list");
                }
            });
        }
        {
            let t = tw.clone();
            view_grid_btn.connect_toggled(move |b| {
                if b.is_active() {
                    t.left_pane.set_view_mode("grid");
                    t.right_pane.set_view_mode("grid");
                }
            });
        }
        {
            let t = tw.clone();
            split_btn.connect_toggled(move |b| {
                let open = b.is_active();
                t.right_pane.widget.set_visible(open);
                if open {
                    let avail = (t.window.width() - t.main_split.position()).max(400);
                    t.panes_box.set_position(avail / 2);
                    t.set_active_pane(t.active_is_right.get());
                } else {
                    t.set_active_pane(false);
                }
            });
        }
        {
            let t = tw.clone();
            preview_btn.connect_toggled(move |b| {
                let show = b.is_active();
                t.inspector.set_visible(show);
                if show {
                    let p = t.active_pane();
                    t.inspector
                        .inspect_selection(&p.selected_entries(), &p.current_dir(), p.item_count(), p.disk_usage());
                }
            });
        }
        {
            let t = tw.clone();
            term_btn.connect_clicked(move |_| t.terminal.toggle(&t.active_pane().current_dir()));
        }
        {
            let t = tw.clone();
            rename_btn.connect_clicked(move |_| t.handle_rename_action());
        }
        {
            let t = tw.clone();
            bm_btn.connect_clicked(move |_| {
                let dir = t.active_pane().current_dir();
                t.sidebar.add_bookmark(&dir);
                t.set_toast(&format!("Bookmarked {}", dir.display()));
            });
        }

        // Global keyboard shortcuts & optional Vim bindings
        let key_ctrl = EventControllerKey::new();
        {
            let t = tw.clone();
            let sb_btn = sidebar_btn.clone();
            let sp_btn = split_btn.clone();
            let pv_btn = preview_btn.clone();
            key_ctrl.connect_key_pressed(move |_, key, _, mods| {
                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                let alt = mods.contains(gdk::ModifierType::ALT_MASK);
                let typing = gtk4::prelude::GtkWindowExt::focus(&t.window)
                    .map(|w| w.is::<gtk4::Editable>() || w.is::<gtk4::TextView>())
                    .unwrap_or(false);

                if key == gdk::Key::F1 {
                    open_shortcuts_dialog(&t.window);
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::F2 {
                    t.handle_rename_action();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::F3 {
                    sp_btn.set_active(!sp_btn.is_active());
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::F4 {
                    t.terminal.toggle(&t.active_pane().current_dir());
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::F5 {
                    t.active_pane().reload();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::F9 {
                    sb_btn.set_active(!sb_btn.is_active());
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::space && !typing && !ctrl && !alt {
                    pv_btn.set_active(!pv_btn.is_active());
                    return glib::Propagation::Stop;
                }
                if ctrl && shift && (key == gdk::Key::N || key == gdk::Key::n) {
                    t.prompt_new_folder();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::l || key == gdk::Key::L) {
                    t.active_pane().focus_pathbar_edit();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::f || key == gdk::Key::F) {
                    t.active_pane().show_filter();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::t || key == gdk::Key::T) {
                    let p = t.active_pane();
                    p.open_new_tab(p.current_dir());
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::w || key == gdk::Key::W) {
                    let p = t.active_pane();
                    p.close_tab(p.active_tab_index());
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::h || key == gdk::Key::H) {
                    let next = !t.active_pane().show_hidden();
                    t.left_pane.set_show_hidden(next);
                    t.right_pane.set_show_hidden(next);
                    t.sidebar.set_show_hidden(next);
                    t.set_toast(if next { "Showing hidden files" } else { "Hiding hidden files" });
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::d || key == gdk::Key::D) {
                    let dir = t.active_pane().current_dir();
                    t.sidebar.add_bookmark(&dir);
                    t.set_toast(&format!("Bookmarked {}", dir.display()));
                    return glib::Propagation::Stop;
                }
                if ctrl && shift && (key == gdk::Key::Z || key == gdk::Key::z) {
                    t.trigger_redo();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::z || key == gdk::Key::Z) && !typing {
                    t.trigger_undo();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::r || key == gdk::Key::R) {
                    t.open_bulk_rename_for_active();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::c || key == gdk::Key::C) && !typing {
                    let paths: Vec<PathBuf> = t
                        .active_pane()
                        .selected_entries()
                        .into_iter()
                        .map(|e| e.path)
                        .collect();
                    if !paths.is_empty() {
                        t.set_toast(&format!("Copied {} item(s)", paths.len()));
                        *t.clipboard.borrow_mut() = ClipboardState { paths, cut: false };
                        return glib::Propagation::Stop;
                    }
                }
                if ctrl && (key == gdk::Key::x || key == gdk::Key::X) && !typing {
                    let paths: Vec<PathBuf> = t
                        .active_pane()
                        .selected_entries()
                        .into_iter()
                        .map(|e| e.path)
                        .collect();
                    if !paths.is_empty() {
                        t.set_toast(&format!("Cut {} item(s)", paths.len()));
                        *t.clipboard.borrow_mut() = ClipboardState { paths, cut: true };
                        return glib::Propagation::Stop;
                    }
                }
                if ctrl && (key == gdk::Key::v || key == gdk::Key::V) && !typing {
                    t.paste_into(t.active_pane().current_dir());
                    return glib::Propagation::Stop;
                }
                if alt && key == gdk::Key::Left {
                    t.active_pane().go_back();
                    return glib::Propagation::Stop;
                }
                if alt && key == gdk::Key::Right {
                    t.active_pane().go_forward();
                    return glib::Propagation::Stop;
                }
                if alt && key == gdk::Key::Up {
                    t.active_pane().go_up();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::BackSpace && !typing {
                    t.active_pane().go_up();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Delete && !typing {
                    let targets: Vec<PathBuf> = t
                        .active_pane()
                        .selected_entries()
                        .into_iter()
                        .map(|e| e.path)
                        .collect();
                    if !targets.is_empty() {
                        t.runtime.ops.submit(FileOpKind::Trash {
                            targets,
                            trash_root: t.xdg.trash_dir.clone(),
                        });
                        return glib::Propagation::Stop;
                    }
                }
                if key == gdk::Key::Tab && !typing && t.right_pane.widget.is_visible() {
                    let next = !t.active_is_right.get();
                    t.set_active_pane(next);
                    return glib::Propagation::Stop;
                }

                if t.vim_mode.get() && !typing && !ctrl && !alt {
                    match key {
                        gdk::Key::j => {
                            t.active_pane().move_selection(1);
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::k => {
                            t.active_pane().move_selection(-1);
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::h => {
                            t.active_pane().go_up();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::l => {
                            t.active_pane().activate_selected();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::g => {
                            t.active_pane().select_edge(false);
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::G => {
                            t.active_pane().select_edge(true);
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::slash => {
                            t.active_pane().show_filter();
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::colon => {
                            t.active_pane().focus_pathbar_edit();
                            return glib::Propagation::Stop;
                        }
                        _ => {}
                    }
                }

                glib::Propagation::Proceed
            });
        }
        window.add_controller(key_ctrl);

        // Subscribe to background FileOpsManager events
        let ops_rx = tw.runtime.ops.subscribe();
        {
            let tw_ops = tw.clone();
            glib::spawn_future_local(async move {
                while let Ok(evt) = ops_rx.recv().await {
                    match evt {
                        OpsEvent::Progress(prog) => {
                            tw_ops.jobs_map.borrow_mut().insert(prog.job_id, prog);
                            let list: Vec<JobProgress> =
                                tw_ops.jobs_map.borrow().values().cloned().collect();
                            let active_count = list
                                .iter()
                                .filter(|j| {
                                    matches!(
                                        j.status,
                                        JobStatus::Running
                                            | JobStatus::Paused
                                            | JobStatus::WaitingConflict
                                    )
                                })
                                .count();
                            if active_count > 0 {
                                tw_ops
                                    .status_jobs
                                    .set_text(&format!("{active_count} active job(s)"));
                            } else {
                                tw_ops.status_jobs.set_text("");
                            }
                            rebuild_jobs_popover(&tw_ops.jobs_popover, &list, &tw_ops.runtime);
                        }
                        OpsEvent::Conflict(req) => {
                            open_conflict_dialog(&tw_ops.window, req);
                        }
                        OpsEvent::Error(_) => {}
                        OpsEvent::DirDirty(dir) => {
                            if tw_ops.left_pane.current_dir() == dir {
                                tw_ops.left_pane.reload();
                            }
                            if tw_ops.right_pane.widget.is_visible()
                                && tw_ops.right_pane.current_dir() == dir
                            {
                                tw_ops.right_pane.reload();
                            }
                        }
                    }
                }
            });
        }

        // Persist session state on close
        {
            let t = tw.clone();
            window.connect_close_request(move |w| {
                let state = SessionState {
                    left_tabs: t.left_pane.tab_paths(),
                    left_active_tab: t.left_pane.active_tab_index(),
                    right_tabs: t.right_pane.tab_paths(),
                    right_active_tab: t.right_pane.active_tab_index(),
                    dual_pane_open: t.right_pane.widget.is_visible(),
                    sidebar_visible: t.sidebar.widget.is_visible(),
                    sidebar_mode: t.sidebar.mode(),
                    view_mode: t.left_pane.view_mode(),
                    sort_column: match t.left_pane.sort_column() {
                        SortColumn::Name => "name",
                        SortColumn::Size => "size",
                        SortColumn::Modified => "modified",
                        SortColumn::Kind => "kind",
                    }
                    .into(),
                    sort_order: match t.left_pane.sort_order() {
                        SortOrder::Ascending => "asc",
                        SortOrder::Descending => "desc",
                    }
                    .into(),
                    show_hidden: t.left_pane.show_hidden(),
                    vim_mode: t.vim_mode.get(),
                    window_opacity: t.window_opacity.get(),
                    glass_theme: t.glass_theme.borrow().clone(),
                    accent_color: t.accent_color.borrow().clone(),
                    corner_radius: t.corner_radius.get(),
                    font_size: t.font_size.get(),
                    alternating_rows: t.alternating_rows.get(),
                    default_folder_color: t.default_folder_color.borrow().clone(),
                    compact_rows: t.compact_rows.get(),
                    preview_visible: t.inspector.is_visible(),
                    sidebar_width: t.main_split.position().clamp(160, 480),
                    window_width: w.width(),
                    window_height: w.height(),
                };
                let xdg = t.xdg.clone();
                let _ = t.runtime.spawn(async move {
                    let _ = state.save_async(&xdg).await;
                });
                glib::Propagation::Proceed
            });
        }

        tw.sidebar.sync_active_path(&tw.active_pane().current_dir());
        tw.update_status_bar();
        tw
    }

    fn refresh_all_folder_colors(&self) {
        self.left_pane.refresh_icons();
        self.right_pane.refresh_icons();
        self.sidebar.refresh_folder_icons();
        if self.inspector.is_visible() {
            let p = self.active_pane();
            self.inspector.inspect_selection(
                &p.selected_entries(),
                &p.current_dir(),
                p.item_count(),
                p.disk_usage(),
            );
        }
    }

    fn apply_theme(&self) {
        let css = build_theme_css(&ThemeOptions {
            opacity: self.window_opacity.get(),
            preset: self.glass_theme.borrow().clone(),
            accent: self.accent_color.borrow().clone(),
            corner_radius: self.corner_radius.get(),
            font_size: self.font_size.get(),
            compact_rows: self.compact_rows.get(),
            alternating_rows: self.alternating_rows.get(),
        });
        self.css_provider.load_from_string(&css);
    }

    fn build_appearance_popover(&self, popover: &Popover) {
        let root = GtkBox::new(Orientation::Vertical, 7);
        root.set_margin_start(12);
        root.set_margin_end(12);
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_width_request(280);

        let sec1 = Label::new(Some("GLASS & AESTHETICS"));
        sec1.add_css_class("thunder-popover-section");
        sec1.set_xalign(0.0);
        root.append(&sec1);

        // Opacity slider (45% - 100%)
        let op_row = GtkBox::new(Orientation::Horizontal, 6);
        let op_lbl = Label::new(Some("Transparency / Opacity"));
        op_lbl.set_xalign(0.0);
        op_lbl.set_hexpand(true);
        let op_val = Label::new(Some(&format!("{:.0}%", self.window_opacity.get() * 100.0)));
        op_val.add_css_class("thunder-badge");
        op_row.append(&op_lbl);
        op_row.append(&op_val);
        root.append(&op_row);

        let scale = Scale::with_range(Orientation::Horizontal, 0.45, 1.0, 0.01);
        scale.set_value(self.window_opacity.get());
        scale.set_draw_value(false);
        {
            let t = self.clone();
            let val_lbl = op_val.clone();
            scale.connect_value_changed(move |s| {
                let v = s.value().clamp(0.45, 1.0);
                t.window_opacity.set(v);
                val_lbl.set_text(&format!("{:.0}%", v * 100.0));
                t.apply_theme();
            });
        }
        root.append(&scale);

        // Glass Theme selector (6 presets)
        let theme_row = GtkBox::new(Orientation::Horizontal, 8);
        let theme_lbl = Label::new(Some("Glass Theme"));
        theme_lbl.set_xalign(0.0);
        theme_lbl.set_hexpand(true);
        let model = StringList::new(&[
            "Tahoe Glass",
            "Obsidian",
            "Midnight",
            "Aurora",
            "Rose Quartz",
            "Native",
        ]);
        let dd = DropDown::new(Some(model), gtk4::Expression::NONE);
        dd.set_selected(match self.glass_theme.borrow().as_str() {
            "obsidian" => 1,
            "midnight" => 2,
            "aurora" => 3,
            "rose" => 4,
            "native" => 5,
            _ => 0,
        });
        {
            let t = self.clone();
            dd.connect_selected_notify(move |d| {
                let key = match d.selected() {
                    1 => "obsidian",
                    2 => "midnight",
                    3 => "aurora",
                    4 => "rose",
                    5 => "native",
                    _ => "tahoe",
                };
                *t.glass_theme.borrow_mut() = key.to_string();
                t.apply_theme();
            });
        }
        theme_row.append(&theme_lbl);
        theme_row.append(&dd);
        root.append(&theme_row);

        // Accent color swatches
        let acc_lbl = Label::new(Some("Accent Color"));
        acc_lbl.set_xalign(0.0);
        acc_lbl.add_css_class("thunder-popover-section");
        root.append(&acc_lbl);

        let acc_row = GtkBox::new(Orientation::Horizontal, 4);
        let acc_btns: Rc<RefCell<Vec<(&'static str, [u8; 3], Button)>>> =
            Rc::new(RefCell::new(Vec::new()));
        for (id, label, _, rgb) in ACCENT_SWATCHES {
            let is_active = self.accent_color.borrow().eq_ignore_ascii_case(id);
            let b = make_swatch_button(id, label, *rgb, is_active, &self.icon_cache);
            let t = self.clone();
            let all = acc_btns.clone();
            let key = *id;
            b.connect_clicked(move |_| {
                *t.accent_color.borrow_mut() = key.to_string();
                for (k, crgb, btn) in all.borrow().iter() {
                    let ring = *k == key;
                    let tex = t.icon_cache.get_or_render_dot(k, *crgb, 22, ring);
                    if let Some(img) = btn.child().and_downcast::<gtk4::Image>() {
                        img.set_paintable(Some(&tex));
                    }
                }
                t.apply_theme();
            });
            acc_btns.borrow_mut().push((*id, *rgb, b.clone()));
            acc_row.append(&b);
        }
        root.append(&acc_row);

        // Default Folder Color swatches (applies to untagged folders globally)
        let fc_lbl = Label::new(Some("Default Folder Color"));
        fc_lbl.set_xalign(0.0);
        fc_lbl.add_css_class("thunder-popover-section");
        root.append(&fc_lbl);

        let fc_row = GtkBox::new(Orientation::Horizontal, 4);
        let fc_btns: Rc<RefCell<Vec<(&'static str, [u8; 3], Button)>>> =
            Rc::new(RefCell::new(Vec::new()));
        {
            let sys_rgb = [100, 116, 139];
            let is_active = self.default_folder_color.borrow().eq_ignore_ascii_case("system");
            let sys_b = make_swatch_button(
                "system",
                "System default folder icons",
                sys_rgb,
                is_active,
                &self.icon_cache,
            );
            let t = self.clone();
            let all = fc_btns.clone();
            sys_b.connect_clicked(move |_| {
                *t.default_folder_color.borrow_mut() = "system".into();
                for (k, crgb, btn) in all.borrow().iter() {
                    let ring = *k == "system";
                    let tex = t.icon_cache.get_or_render_dot(k, *crgb, 22, ring);
                    if let Some(img) = btn.child().and_downcast::<gtk4::Image>() {
                        img.set_paintable(Some(&tex));
                    }
                }
                t.refresh_all_folder_colors();
            });
            fc_btns.borrow_mut().push(("system", sys_rgb, sys_b.clone()));
            fc_row.append(&sys_b);
        }
        for sw in FOLDER_SWATCHES {
            let is_active = self.default_folder_color.borrow().eq_ignore_ascii_case(sw.id);
            let b = make_swatch_button(sw.id, sw.label, sw.tab_rgb, is_active, &self.icon_cache);
            let t = self.clone();
            let all = fc_btns.clone();
            let sw_id = sw.id;
            b.connect_clicked(move |_| {
                *t.default_folder_color.borrow_mut() = sw_id.into();
                for (k, crgb, btn) in all.borrow().iter() {
                    let ring = *k == sw_id;
                    let tex = t.icon_cache.get_or_render_dot(k, *crgb, 22, ring);
                    if let Some(img) = btn.child().and_downcast::<gtk4::Image>() {
                        img.set_paintable(Some(&tex));
                    }
                }
                t.refresh_all_folder_colors();
            });
            fc_btns.borrow_mut().push((sw.id, sw.tab_rgb, b.clone()));
            fc_row.append(&b);
        }
        root.append(&fc_row);

        // Corner Radius slider
        let rad_row = GtkBox::new(Orientation::Horizontal, 6);
        let rad_lbl = Label::new(Some("Corner Radius"));
        rad_lbl.set_xalign(0.0);
        rad_lbl.set_hexpand(true);
        let rad_val = Label::new(Some(&format!("{}px", self.corner_radius.get())));
        rad_val.add_css_class("thunder-badge");
        rad_row.append(&rad_lbl);
        rad_row.append(&rad_val);
        root.append(&rad_row);

        let rad_scale = Scale::with_range(Orientation::Horizontal, 0.0, 14.0, 1.0);
        rad_scale.set_value(self.corner_radius.get() as f64);
        rad_scale.set_draw_value(false);
        {
            let t = self.clone();
            let val_lbl = rad_val.clone();
            rad_scale.connect_value_changed(move |s| {
                let v = s.value().round().clamp(0.0, 14.0) as u32;
                t.corner_radius.set(v);
                val_lbl.set_text(&format!("{v}px"));
                t.apply_theme();
            });
        }
        root.append(&rad_scale);

        // Font Size slider
        let fs_row = GtkBox::new(Orientation::Horizontal, 6);
        let fs_lbl = Label::new(Some("Font Size"));
        fs_lbl.set_xalign(0.0);
        fs_lbl.set_hexpand(true);
        let fs_val = Label::new(Some(&format!("{}px", self.font_size.get())));
        fs_val.add_css_class("thunder-badge");
        fs_row.append(&fs_lbl);
        fs_row.append(&fs_val);
        root.append(&fs_row);

        let fs_scale = Scale::with_range(Orientation::Horizontal, 11.0, 16.0, 1.0);
        fs_scale.set_value(self.font_size.get() as f64);
        fs_scale.set_draw_value(false);
        {
            let t = self.clone();
            let val_lbl = fs_val.clone();
            fs_scale.connect_value_changed(move |s| {
                let v = s.value().round().clamp(11.0, 16.0) as u32;
                t.font_size.set(v);
                val_lbl.set_text(&format!("{v}px"));
                t.apply_theme();
            });
        }
        root.append(&fs_scale);

        // Switches
        let alt_sw = add_switch_row(&root, "Alternating Rows", self.alternating_rows.get());
        {
            let t = self.clone();
            alt_sw.connect_active_notify(move |sw| {
                t.alternating_rows.set(sw.is_active());
                t.apply_theme();
            });
        }

        let compact_sw = add_switch_row(&root, "Compact Rows", self.compact_rows.get());
        {
            let t = self.clone();
            compact_sw.connect_active_notify(move |sw| {
                t.compact_rows.set(sw.is_active());
                t.apply_theme();
            });
        }

        let hidden_sw = add_switch_row(&root, "Show Hidden Files", self.active_pane().show_hidden());
        {
            let t = self.clone();
            hidden_sw.connect_active_notify(move |sw| {
                let v = sw.is_active();
                t.left_pane.set_show_hidden(v);
                t.right_pane.set_show_hidden(v);
                t.sidebar.set_show_hidden(v);
            });
        }

        let vim_sw = add_switch_row(&root, "Vim Keybindings", self.vim_mode.get());
        {
            let t = self.clone();
            vim_sw.connect_active_notify(move |sw| {
                let v = sw.is_active();
                t.vim_mode.set(v);
                t.vim_badge.set_visible(v);
            });
        }

        root.append(&gtk4::Separator::new(Orientation::Horizontal));

        let new_file_btn = menu_action_btn("New Empty File…");
        {
            let t = self.clone();
            let pop = popover.clone();
            new_file_btn.connect_clicked(move |_| {
                pop.popdown();
                t.prompt_new_file();
            });
        }
        let connect_btn = menu_action_btn("Connect to Server…");
        {
            let t = self.clone();
            let pop = popover.clone();
            connect_btn.connect_clicked(move |_| {
                pop.popdown();
                t.open_connect_server();
            });
        }
        let actions_btn = menu_action_btn("Custom Actions…");
        {
            let t = self.clone();
            let pop = popover.clone();
            actions_btn.connect_clicked(move |_| {
                pop.popdown();
                open_custom_actions_dialog(&t.window, t.actions.clone(), t.xdg.clone(), t.runtime.clone());
            });
        }
        let shortcuts_btn = menu_action_btn("Keyboard Shortcuts (F1)");
        {
            let t = self.clone();
            let pop = popover.clone();
            shortcuts_btn.connect_clicked(move |_| {
                pop.popdown();
                open_shortcuts_dialog(&t.window);
            });
        }
        root.append(&new_file_btn);
        root.append(&connect_btn);
        root.append(&actions_btn);
        root.append(&shortcuts_btn);

        popover.set_child(Some(&root));
    }

    fn active_pane(&self) -> &FilePane {
        if self.active_is_right.get() && self.right_pane.widget.is_visible() {
            &self.right_pane
        } else {
            &self.left_pane
        }
    }

    fn set_active_pane(&self, is_right: bool) {
        self.active_is_right.set(is_right);
        let dual = self.right_pane.widget.is_visible();
        self.left_pane.set_active_style(dual && !is_right);
        self.right_pane.set_active_style(dual && is_right);
        let p = self.active_pane();
        self.sidebar.sync_active_path(&p.current_dir());
        if self.inspector.is_visible() {
            self.inspector
                .inspect_selection(&p.selected_entries(), &p.current_dir(), p.item_count(), p.disk_usage());
        }
        self.update_status_bar();
    }

    fn paste_into(&self, dest_dir: PathBuf) {
        let clip = self.clipboard.borrow().clone();
        if clip.paths.is_empty() {
            return;
        }
        let op = if clip.cut {
            self.clipboard.borrow_mut().paths.clear();
            FileOpKind::Move {
                sources: clip.paths,
                dest_dir,
            }
        } else {
            FileOpKind::Copy {
                sources: clip.paths,
                dest_dir,
            }
        };
        self.runtime.ops.submit(op);
    }

    fn open_connect_server(&self) {
        let tw = self.clone();
        let tw2 = self.clone();
        open_connect_server_dialog(
            &self.window,
            self.runtime.clone(),
            move |mp| {
                tw.sidebar.refresh_mounts();
                if let Some(path) = mp {
                    tw.active_pane().navigate_to(path, true);
                }
            },
            move |msg| tw2.set_toast(&msg),
        );
    }

    fn trigger_undo(&self) {
        let rt = self.runtime.clone();
        let hist = rt.ops.history.clone();
        let (tx, rx) = async_channel::bounded(1);
        rt.spawn(async move {
            let _ = tx.send(hist.undo().await).await;
        });
        let tw = self.clone();
        glib::spawn_future_local(async move {
            match rx.recv().await {
                Ok(Ok(Some((label, dirty)))) => {
                    for d in dirty {
                        if tw.left_pane.current_dir() == d {
                            tw.left_pane.reload();
                        }
                        if tw.right_pane.widget.is_visible() && tw.right_pane.current_dir() == d {
                            tw.right_pane.reload();
                        }
                    }
                    tw.set_toast(&format!("Undid {label}"));
                }
                Ok(Ok(None)) => tw.set_toast("Nothing to undo"),
                Ok(Err(e)) => tw.set_toast(&format!("Undo failed: {e}")),
                Err(_) => {}
            }
        });
    }

    fn trigger_redo(&self) {
        let rt = self.runtime.clone();
        let hist = rt.ops.history.clone();
        let (tx, rx) = async_channel::bounded(1);
        rt.spawn(async move {
            let _ = tx.send(hist.redo().await).await;
        });
        let tw = self.clone();
        glib::spawn_future_local(async move {
            match rx.recv().await {
                Ok(Ok(Some((label, dirty)))) => {
                    for d in dirty {
                        if tw.left_pane.current_dir() == d {
                            tw.left_pane.reload();
                        }
                        if tw.right_pane.widget.is_visible() && tw.right_pane.current_dir() == d {
                            tw.right_pane.reload();
                        }
                    }
                    tw.set_toast(&format!("Redid {label}"));
                }
                Ok(Ok(None)) => tw.set_toast("Nothing to redo"),
                Ok(Err(e)) => tw.set_toast(&format!("Redo failed: {e}")),
                Err(_) => {}
            }
        });
    }

    fn prompt_new_folder(&self) {
        let pane = self.active_pane().clone();
        open_text_prompt(
            &self.window,
            "New Folder",
            "Folder name",
            "New Folder",
            "Create",
            move |name| pane.create_new_folder(&name),
        );
    }

    fn prompt_new_file(&self) {
        let pane = self.active_pane().clone();
        open_text_prompt(
            &self.window,
            "New Empty File",
            "filename.txt",
            "untitled.txt",
            "Create",
            move |name| pane.create_new_file(&name),
        );
    }

    fn prompt_rename_single(&self, entry: crate::fs::FileEntry) {
        let pane = self.active_pane().clone();
        let from = entry.path.clone();
        let orig_name = entry.name.clone();
        open_text_prompt(
            &self.window,
            "Rename",
            "New name",
            &orig_name,
            "Rename",
            move |new_name| {
                if new_name != entry.name {
                    pane.rename_single(from.clone(), &new_name);
                }
            },
        );
    }

    fn handle_rename_action(&self) {
        let sel = self.active_pane().selected_entries();
        if sel.len() == 1 {
            self.prompt_rename_single(sel[0].clone());
        } else {
            self.open_bulk_rename_for_active();
        }
    }

    fn open_bulk_rename_for_active(&self) {
        let entries = self.active_pane().selected_entries();
        if entries.is_empty() {
            self.set_toast("Select one or more items to rename");
            return;
        }
        let pane = self.active_pane().clone();
        open_bulk_renamer(&self.window, entries, self.runtime.clone(), move || {
            pane.reload();
        });
    }

    fn execute_palette_command(&self, raw: &str) {
        let parts: Vec<&str> = raw.split_whitespace().collect();
        let Some(cmd) = parts.first().copied() else {
            return;
        };
        match cmd {
            "split" => {
                let next = !self.right_pane.widget.is_visible();
                self.right_pane.widget.set_visible(next);
                if next {
                    let avail = (self.window.width() - self.main_split.position()).max(400);
                    self.panes_box.set_position(avail / 2);
                }
                self.set_active_pane(if next { self.active_is_right.get() } else { false });
            }
            "term" | "terminal" => self.terminal.toggle(&self.active_pane().current_dir()),
            "preview" | "inspector" => {
                let show = !self.inspector.is_visible();
                self.inspector.set_visible(show);
                if show {
                    let p = self.active_pane();
                    self.inspector.inspect_selection(
                        &p.selected_entries(),
                        &p.current_dir(),
                        p.item_count(),
                        p.disk_usage(),
                    );
                }
            }
            "mkdir" => {
                if let Some(name) = parts.get(1) {
                    self.active_pane().create_new_folder(name);
                } else {
                    self.prompt_new_folder();
                }
            }
            "touch" => {
                if let Some(name) = parts.get(1) {
                    self.active_pane().create_new_file(name);
                } else {
                    self.prompt_new_file();
                }
            }
            "opacity" => {
                if let Some(raw_v) = parts.get(1).and_then(|s| s.parse::<f64>().ok()) {
                    let v = if raw_v > 1.0 { raw_v / 100.0 } else { raw_v };
                    self.window_opacity.set(v.clamp(0.45, 1.0));
                    self.apply_theme();
                }
            }
            "theme" => {
                if let Some(name) = parts.get(1) {
                    *self.glass_theme.borrow_mut() = name.to_string();
                    self.apply_theme();
                }
            }
            "accent" => {
                if let Some(name) = parts.get(1) {
                    *self.accent_color.borrow_mut() = name.to_string();
                    self.apply_theme();
                }
            }
            "radius" => {
                if let Some(r) = parts.get(1).and_then(|s| s.parse::<u32>().ok()) {
                    self.corner_radius.set(r.clamp(0, 14));
                    self.apply_theme();
                }
            }
            "font" => {
                if let Some(sz) = parts.get(1).and_then(|s| s.parse::<u32>().ok()) {
                    self.font_size.set(sz.clamp(11, 16));
                    self.apply_theme();
                }
            }
            "folder-color" => {
                if let Some(color) = parts.get(1) {
                    *self.default_folder_color.borrow_mut() = color.to_string();
                    self.refresh_all_folder_colors();
                }
            }
            "rename" => self.handle_rename_action(),
            "hidden" => {
                let next = !self.active_pane().show_hidden();
                self.left_pane.set_show_hidden(next);
                self.right_pane.set_show_hidden(next);
            }
            "grid" => {
                self.left_pane.set_view_mode("grid");
                self.right_pane.set_view_mode("grid");
            }
            "list" => {
                self.left_pane.set_view_mode("list");
                self.right_pane.set_view_mode("list");
            }
            "vim" => {
                let next = !self.vim_mode.get();
                self.vim_mode.set(next);
                self.vim_badge.set_visible(next);
                self.set_toast(if next { "Vim bindings enabled" } else { "Vim bindings disabled" });
            }
            "sort" => {
                let col = match parts.get(1).copied().unwrap_or("name") {
                    "size" => SortColumn::Size,
                    "date" | "modified" => SortColumn::Modified,
                    "type" | "kind" => SortColumn::Kind,
                    _ => SortColumn::Name,
                };
                let order = if parts.get(2).copied() == Some("desc") {
                    SortOrder::Descending
                } else {
                    SortOrder::Ascending
                };
                self.active_pane().set_sort(col, order);
            }
            "sync-term" => self.terminal.sync_dir(&self.active_pane().current_dir()),
            _ => self.set_toast(&format!("Unknown command: :{cmd}")),
        }
    }

    fn update_status_bar(&self) {
        let pane = self.active_pane();
        let total = pane.item_count();
        self.status_items.set_text(&format!("{total} items"));

        let sel = pane.selected_entries();
        if sel.is_empty() {
            self.status_selection.set_text("");
        } else {
            let bytes: u64 = sel.iter().map(|e| e.size_bytes).sum();
            self.status_selection.set_text(&format!(
                "{} selected ({})",
                sel.len(),
                format_bytes(bytes)
            ));
        }

        let usage = pane.disk_usage();
        self.sidebar.update_disk_usage(usage);
        if let Some(du) = usage {
            self.status_disk
                .set_text(&format!("Free: {}", format_bytes(du.available_bytes)));
        } else {
            self.status_disk.set_text("Free: —");
        }
    }

    fn set_toast(&self, msg: &str) {
        self.toast_lbl.set_text(msg);
    }
}

fn add_switch_row(parent: &GtkBox, label: &str, active: bool) -> Switch {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let lbl = Label::new(Some(label));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    let sw = Switch::new();
    sw.set_active(active);
    sw.set_valign(Align::Center);
    row.append(&lbl);
    row.append(&sw);
    parent.append(&row);
    sw
}

fn menu_action_btn(label: &str) -> Button {
    let b = Button::with_label(label);
    b.set_has_frame(false);
    if let Some(lbl) = b.child().and_downcast::<Label>() {
        lbl.set_xalign(0.0);
    }
    b
}
