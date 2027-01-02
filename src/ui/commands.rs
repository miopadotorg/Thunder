// src/ui/commands.rs — What the window's commands do
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};

use crate::config::actions::glob_match;
use crate::config::folder_colors::FOLDER_SWATCHES;
use crate::config::SessionState;
use crate::fs::archive::{archive_stem, detect_archive_format};
use crate::fs::ops::{count_items, FileOpKind};
use crate::fs::scanner::read_entry;
use crate::fs::util::split_name;
use crate::fs::{trash, FileEntry, SortOrder};
use crate::ui::action_bar::{self, Situation};
use crate::ui::cells::Column;
use crate::ui::clipboard;
use crate::ui::dialogs::{self, NamePrompt, Style};
use crate::ui::dnd::Dest;
use crate::ui::keys::COMMANDS;
use crate::ui::location::Location;
use crate::ui::menu::{self, PaneMenu};
use crate::ui::open::{self, RunChoice};
use crate::ui::pane::{FilePane, ViewMode};
use crate::ui::theme::{themes, ACCENTS};
use crate::ui::window::{parse_sort_column, windows, Start, ThunderWindow};

/// Commands that need selected items.
const NEEDS_SELECTION: &[&str] = &[
    "open", "open-in-tab", "open-in-window", "copy", "cut", "duplicate", "link", "rename", "trash", "delete", "restore",
    "compress", "copy-to-other-pane", "move-to-other-pane", "open-with-other", "shelve",
];

/// Names the items in a question.
fn describe(entries: &[Rc<FileEntry>]) -> String {
    match entries {
        [one] => format!("“{}”", one.name),
        many => count_items(many.len()),
    }
}

fn paths(entries: &[Rc<FileEntry>]) -> Vec<PathBuf> {
    entries.iter().map(|e| e.path.clone()).collect()
}

/// "New Folder", or "New Folder 2" and so on if that is taken.
fn free_name(pane: &FilePane, name: &str) -> String {
    let (stem, ext) = split_name(name.as_ref(), false);
    let (stem, ext) = (stem.to_string_lossy(), ext.to_string_lossy());
    let mut names = std::iter::once(name.to_string()).chain((2..).map(|n| format!("{stem} {n}{ext}")));
    names.find(|n| !pane.has_name(n)).unwrap_or_default()
}

/// Whether `name` matches one of the patterns, which are separated by semicolons. Text without
/// a wildcard may be anywhere in the name.
fn matches_patterns(patterns: &str, name: &str) -> bool {
    patterns.split(';').map(str::trim).filter(|p| !p.is_empty()).any(|p| {
        if p.contains(['*', '?']) { glob_match(p, name) } else { glob_match(&format!("*{p}*"), name) }
    })
}

impl ThunderWindow {
    // -- Setup ----------------------------------------------------------------------------------

    fn add(&self, name: &str, run: impl Fn(&Self) + 'static) {
        self.add_with(name, None, None, move |w, _| run(w));
    }

    fn add_toggle(&self, name: &str, on: bool, run: impl Fn(&Self) + 'static) {
        self.add_with(name, None, Some(on.to_variant()), move |w, _| run(w));
    }

    fn add_text(&self, name: &str, state: Option<&str>, run: impl Fn(&Self, &str) + 'static) {
        self.add_with(name, Some(glib::VariantTy::STRING), state.map(ToVariant::to_variant), move |w, v| {
            if let Some(text) = v.and_then(|v| v.str()) {
                run(w, text);
            }
        });
    }

    fn add_with(
        &self,
        name: &str,
        param: Option<&glib::VariantTy>,
        state: Option<glib::Variant>,
        run: impl Fn(&Self, Option<&glib::Variant>) + 'static,
    ) {
        let action = match state {
            Some(s) => gio::SimpleAction::new_stateful(name, param, &s),
            None => gio::SimpleAction::new(name, param),
        };
        action.connect_activate(glib::clone!(
            #[weak(rename_to = me)]
            self,
            move |_, value| run(&me, value)
        ));
        self.window.add_action(&action);
    }

    pub(super) fn add_actions(&self, session: &SessionState) {
        // Navigation
        self.add("open", |w| w.open_entries(w.pane().selected()));
        self.add("back", |w| w.pane().go_back(false));
        self.add("forward", |w| w.pane().go_back(true));
        self.add("up", |w| w.pane().go_up());
        self.add("home", |w| w.pane().go_path(&dirs::home_dir().unwrap_or_else(|| "/".into())));
        self.add("edit-path", |w| w.pane().edit_path(None));
        self.add("filter", |w| w.pane().open_filter(false));
        self.add("search", |w| w.pane().open_filter(true));
        self.add("reload", |w| {
            w.pane().refresh();
            w.ctx.refresh_devices();
        });
        self.add("bookmark", |w| {
            if let Location::Dir(dir) = w.pane().location() {
                w.bookmark(&[dir]);
            }
        });
        self.add("bookmark-selected", |w| w.bookmark(&w.pane().selected_paths()));
        self.add("connect-server", |w| {
            let me = w.clone();
            dialogs::open_connect_server_dialog(Some(w.as_window()), "", move |path| me.pane().go_path(&path));
        });
        self.add("show-in-folder", |w| {
            let pane = w.pane();
            let Some(path) = pane.selected_paths().into_iter().next() else { return };
            if let Some(dir) = path.parent().map(Path::to_path_buf) {
                pane.close_filter();
                pane.open_and_select(Location::Dir(dir), vec![path]);
            }
        });

        // Tabs and windows
        self.add("new-tab", |w| {
            let pane = w.pane();
            pane.new_tab(pane.location(), true);
            pane.focus_files();
        });
        self.add("close-tab", |w| {
            if w.pane().close_current_tab() {
                return;
            }
            if w.is_split() {
                w.switch_pane();
                w.set_split(false);
            } else {
                w.window.close();
            }
        });
        self.add("reopen-tab", |w| w.pane().reopen_tab());
        self.add("next-tab", |w| w.pane().cycle_tab(1));
        self.add("previous-tab", |w| w.pane().cycle_tab(-1));
        self.add("open-in-tab", |w| {
            let pane = w.pane();
            let places = w.selected_places();
            let one = places.len() == 1;
            places.into_iter().for_each(|l| pane.new_tab(l, one));
        });
        self.add("open-in-window", |w| w.selected_places().into_iter().for_each(|l| w.new_window(vec![l], Vec::new())));
        self.add("new-window", |w| w.new_window(vec![w.pane().location()], Vec::new()));
        self.add("close-window", |w| w.window.close());
        self.add("quit", |w| w.quit());

        // Files
        self.add("new-folder", |w| w.create("New Folder", None, |path, _| FileOpKind::Mkdir { path }));
        self.add("new-file", |w| w.create("New File", None, |path, template| FileOpKind::CreateFile { path, template }));
        self.add_text("new-from-template", None, |w, file| {
            let file = PathBuf::from(file);
            let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
            w.create(&name, Some(file), |path, template| FileOpKind::CreateFile { path, template });
        });
        self.add("copy", |w| w.copy());
        self.add("cut", |w| {
            let files = w.pane().selected_paths();
            w.ctx.set_clipboard_files(files, true);
        });
        self.add("paste", |w| {
            if let Location::Dir(dir) = w.pane().location() {
                w.paste(dir);
            }
        });
        self.add("paste-into", |w| {
            if let [dir] = w.pane().selected().as_slice() {
                w.paste(dir.path.clone());
            }
        });
        self.add("paste-link", |w| w.paste_links());
        self.add("copy-path", |w| w.copy_path());
        self.add("duplicate", |w| w.submit_and_select(FileOpKind::Duplicate { sources: w.pane().selected_paths() }));
        self.add("link", |w| {
            let pane = w.pane();
            if let Location::Dir(dest_dir) = pane.location() {
                w.submit_and_select(FileOpKind::Link { sources: pane.selected_paths(), dest_dir });
            }
        });
        self.add("rename", |w| w.rename());
        self.add("bulk-rename", |w| w.bulk_rename());
        self.add("trash", |w| {
            // What is in the trash already can only be deleted.
            let files = w.pane().selected_paths();
            if files.iter().any(|f| trash::split_trash_path(f).is_some()) {
                return w.delete();
            }
            w.ctx.submit(FileOpKind::Trash { targets: files, trash_root: w.ctx.xdg.trash_dir.clone() });
        });
        self.add("delete", |w| w.delete());
        self.add("restore", |w| {
            w.ctx.submit(FileOpKind::Restore { items: w.pane().selected_paths() });
        });
        self.add("empty-trash", |w| w.empty_trash());
        self.add("undo", |w| w.undo(false));
        self.add("redo", |w| w.undo(true));
        self.add("compress", |w| w.compress());
        self.add("extract", |w| {
            let Some((archives, dest_dir)) = w.archives() else { return };
            w.submit_and_select(FileOpKind::Extract { archives, dest_dir });
        });
        self.add("extract-to", |w| {
            let Some((archives, dir)) = w.archives() else { return };
            w.choose_folder(&dir, move |w, dest_dir| {
                w.ctx.submit(FileOpKind::Extract { archives, dest_dir });
            });
        });
        self.add("extract-selected", |w| {
            let Some((archive, members)) = w.selected_members() else { return };
            let start = archive.parent().unwrap_or(Path::new("/")).to_path_buf();
            w.choose_folder(&start, move |w, dest_dir| {
                w.ctx.submit(FileOpKind::ExtractMembers { archive, members, dest_dir, temporary: false });
            });
        });
        self.add("copy-to-other-pane", |w| w.send_to_other_pane(gdk::DragAction::COPY));
        self.add("move-to-other-pane", |w| w.send_to_other_pane(gdk::DragAction::MOVE));
        self.add("shelve", |w| {
            w.ctx.add_to_shelf(w.pane().selected_paths());
            w.pane().select_none();
        });
        self.add("shelf-copy", |w| w.empty_shelf(gdk::DragAction::COPY));
        self.add("shelf-move", |w| w.empty_shelf(gdk::DragAction::MOVE));
        self.add("shelf-clear", |w| w.ctx.edit_shelf(Vec::clear));
        self.add("properties", |w| w.properties());
        self.add("run", |w| {
            let Some(e) = w.pane().selected().first().cloned() else { return };
            let ctx = w.ctx.clone();
            glib::spawn_future_local(async move { open::run_program(&ctx, &e).await });
        });
        self.add_text("open-with", None, |w, id| open::open_with(&w.ctx, id, &w.pane().selected_paths()));
        self.add("open-with-other", |w| {
            let files = w.pane().selected();
            if let Some(first) = files.first() {
                open::choose_application(&w.ctx, Some(w.as_window()), paths(&files), first.mime.clone());
            }
        });
        self.add_text("custom", None, |w, id| w.run_custom(id));

        // Selection
        self.add("select-all", |w| {
            w.pane().select_all();
            w.pane().focus_files();
        });
        self.add("select-none", |w| w.pane().select_none());
        self.add("invert-selection", |w| w.pane().invert_selection());
        self.add("select-pattern", |w| w.select_pattern());

        // View
        for mode in [ViewMode::List, ViewMode::Grid, ViewMode::Compact] {
            self.add_toggle(&format!("view-{}", mode.id()), false, move |w| w.pane().set_view_mode(mode));
        }
        self.add("zoom-in", |w| w.pane().zoom(1));
        self.add("zoom-out", |w| w.pane().zoom(-1));
        self.add("zoom-reset", |w| w.pane().zoom(0));
        self.add_text("sort-by", Some("name"), |w, id| {
            let order = w.pane().sort().1;
            if let Some(column) = parse_sort_column(id) {
                w.pane().set_sort((column, order));
            }
        });
        self.add_toggle("sort-descending", false, |w| {
            let (column, order) = w.pane().sort();
            w.pane().set_sort((column, order.toggle()));
        });
        self.add_toggle("show-hidden", session.show_hidden, |w| {
            let show = !w.is_on("show-hidden");
            w.set_state("show-hidden", &show.to_variant());
            w.all_panes().for_each(|p| p.set_show_hidden(show));
            w.sidebar.set_show_hidden(show);
            w.save_later();
        });
        self.add_toggle("split", false, |w| w.set_split(!w.is_split()));
        self.add("switch-pane", |w| w.switch_pane());
        self.add_toggle("preview", session.preview_visible, |w| {
            let show = !w.is_on("preview");
            w.set_state("preview", &show.to_variant());
            w.inspector.widget().set_visible(show);
            if show {
                w.update_inspector();
            } else {
                w.inspector.stop();
            }
            w.save_later();
        });
        self.add_toggle("sidebar", session.sidebar_visible, |w| {
            let show = !w.is_on("sidebar");
            w.set_state("sidebar", &show.to_variant());
            w.sidebar.widget.set_visible(show);
            w.save_later();
        });
        self.add_toggle("terminal", false, |w| {
            if w.terminal.is_open() {
                w.terminal.hide();
            } else {
                w.terminal.show(&w.pane().location().nearest_folder());
            }
        });

        self.add("appearance", |w| w.open_appearance());

        // Tools
        self.add_toggle("vim-mode", session.vim_mode, |w| {
            let on = !w.is_on("vim-mode");
            w.set_state("vim-mode", &on.to_variant());
            w.set_vim(on);
            w.save_later();
        });
        self.add("custom-actions", |w| dialogs::open_custom_actions_dialog(&w.ctx, Some(w.as_window())));
        self.add("menu", |w| w.open_menu());
        self.add("context-menu", |w| {
            let (x, y) = w.pane().menu_point();
            w.show_menu(x, y);
        });
        self.add("shortcuts", |w| dialogs::open_shortcuts_dialog(&w.ctx, Some(w.as_window())));
        self.add("about", |w| {
            let about = gtk4::AboutDialog::builder()
                .transient_for(&w.window)
                .modal(true)
                .program_name("Thunder")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("A fast file manager for Linux")
                .license_type(gtk4::License::Agpl30)
                .build();
            let icons = gtk4::IconTheme::for_display(&WidgetExt::display(&w.window));
            let own = glib::Bytes::from_static(include_bytes!("../../assets/thunder-fm.svg"));
            match gdk::Texture::from_bytes(&own) {
                // Without an installation there is no icon with this name.
                Ok(logo) if !icons.has_icon("thunder-fm") => about.set_logo(Some(&logo)),
                _ => about.set_logo_icon_name(Some("thunder-fm")),
            }
            about.add_css_class("thunder-dialog");
            about.present();
        });

        debug_assert!(COMMANDS.iter().all(|c| self.action(c.action).is_some()), "every command has an action");
    }

    /// Turns off the commands that make no sense for what is shown and selected.
    pub(super) fn update_actions(&self) {
        let pane = self.pane();
        let selected = pane.selected();
        let any = !selected.is_empty();
        let l = pane.location();
        let (dir, in_archive, in_trash) =
            (matches!(l, Location::Dir(_)), matches!(l, Location::Archive { .. }), l == Location::Trash);
        let places = any && (selected.iter().any(|e| pane.location_of(e).is_some()));
        let archives = dir && any && selected.iter().all(|e| !e.is_dir && detect_archive_format(&e.path).is_some());
        let other = self.other_pane().is_some_and(|p| p.location().folder().is_some());
        let set = |names: &[&str], on: bool| {
            for a in names.iter().filter_map(|n| self.action(n)) {
                a.set_enabled(on);
            }
        };
        set(&["back"], pane.can_go_back());
        set(&["forward"], pane.can_go_forward());
        set(&["up"], l.parent(self.ctx.home_trash()).is_some());
        set(&["open", "copy"], any);
        set(&["open-in-tab", "open-in-window"], places);
        let here = ["new-folder", "new-file", "new-from-template", "paste", "paste-link", "bookmark", "bulk-rename", "custom"];
        set(&here, dir);
        set(&["cut", "duplicate", "link", "rename", "compress", "shelve", "run", "open-with", "open-with-other"], dir && any);
        set(&["paste-into", "bookmark-selected"], dir && any && selected.iter().all(|e| e.is_dir));
        set(&["show-in-folder"], dir && any);
        set(&["trash", "delete"], (dir || in_trash) && any);
        set(&["restore"], in_trash && any);
        set(&["extract", "extract-to"], in_archive || archives);
        set(&["extract-selected"], in_archive);
        set(&["copy-to-other-pane"], other && any);
        set(&["move-to-other-pane"], other && any && dir);
        set(&["properties"], any || !in_trash);
        set(&["copy-path"], !in_archive && (any || dir));
        let shelf = !self.ctx.session.borrow().shelf.is_empty();
        set(&["shelf-copy", "shelf-move"], shelf && dir);
        set(&["shelf-clear"], shelf);
        self.action_bar.show(action_bar::commands(&Situation {
            location: &l,
            selected: selected.len(),
            archives,
            split: self.is_split(),
            searching: pane.is_searching(),
            can_undo: self.ctx.runtime.ops.history.can_undo(),
        }));
    }

    /// Why a command cannot be used now, if that is worth saying.
    pub(super) fn why_not(&self, command: &str) -> Option<&'static str> {
        let pane = self.pane();
        if ["back", "forward", "up"].contains(&command) {
            return None;
        }
        Some(match pane.location() {
            _ if NEEDS_SELECTION.contains(&command) && pane.selected().is_empty() => "Nothing is selected",
            _ if command.starts_with("shelf-") && self.ctx.session.borrow().shelf.is_empty() => "The shelf is empty",
            _ if command.ends_with("-other-pane") => "The other pane has to show a folder",
            _ if command.starts_with("open-in-") => "Only folders can be opened this way",
            Location::Archive { .. } => "This is not possible inside an archive",
            Location::Trash => "This is not possible in the trash",
            Location::Dir(_) if command == "restore" => "Only items in the trash can be restored",
            Location::Dir(_) if command.starts_with("extract") => "Select an archive first",
            Location::Dir(_) => return None,
        })
    }

    // -- Opening --------------------------------------------------------------------------------

    fn selected_places(&self) -> Vec<Location> {
        let pane = self.pane();
        pane.selected().iter().filter_map(|e| pane.location_of(e)).collect()
    }

    pub(super) fn open_entries(&self, entries: Vec<Rc<FileEntry>>) {
        let pane = self.pane();
        if let [one] = entries.as_slice() {
            if let Some(l) = pane.location_of(one) {
                return pane.open(l);
            }
        }
        let (folders, files): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| e.is_dir);
        folders.iter().filter_map(|e| pane.location_of(e)).for_each(|l| pane.new_tab(l, false));
        if files.is_empty() {
            return;
        }
        let Location::Archive { file, .. } = pane.location() else { return self.open_files(files) };
        let members = files.iter().map(|e| e.path.to_string_lossy().into_owned()).collect();
        let me = self.clone();
        open::with_members(&self.ctx, file, members, move |unpacked| {
            glib::spawn_future_local(async move {
                let read = me.ctx.blocking(move || unpacked.iter().filter_map(|p| open_copy(p)).collect::<Vec<_>>()).await;
                me.open_files(read.unwrap_or_default().into_iter().map(Rc::new).collect());
            });
        });
    }

    fn open_files(&self, files: Vec<Rc<FileEntry>>) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let Some((program, choice)) = open::open_files(&me.ctx, Some(me.as_window()), files).await else { return };
            match choice {
                RunChoice::Run => open::run_program(&me.ctx, &program).await,
                RunChoice::RunInTerminal => {
                    let dir = program.path.parent().unwrap_or(Path::new("/"));
                    if let Err(e) = me.terminal.run(dir, &program.path) {
                        me.toast(&e);
                    }
                }
                RunChoice::Show => {}
            }
        });
    }

    /// Connects to a server typed as an address and shows it.
    pub(crate) fn open_address(&self, uri: String) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            me.toast(&format!("Connecting to {uri}…"));
            match dialogs::mount_uri(Some(me.as_window()), &uri).await {
                Ok(path) => me.pane().go_path(&path),
                Err(e) => me.toast(&e),
            }
        });
    }

    pub(super) fn new_window(&self, tabs: Vec<Location>, select: Vec<PathBuf>) {
        let Some(app) = self.window.application() else { return };
        // The new window looks like this one.
        self.update_session();
        ThunderWindow::open(&app, &self.ctx, Start::At(tabs, select));
    }

    fn quit(&self) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let all = windows();
            if all.iter().any(|w| w.terminal.is_busy()) {
                let title = "A program is running in the terminal";
                let text = "It will be stopped when Thunder quits.";
                if !dialogs::confirm(Some(me.as_window()), title, text, "Quit Anyway", Style::Destructive).await {
                    return;
                }
            }
            if me.ask_about_jobs().await {
                // This window's settings are the ones that are kept.
                all.iter().filter(|w| !Rc::ptr_eq(&w.0, &me.0)).for_each(|w| w.close_now());
                me.close_now();
            }
        });
    }

    fn bookmark(&self, dirs: &[PathBuf]) {
        let new = dirs.iter().filter(|d| self.ctx.add_bookmark(d)).count();
        self.toast(match (new, dirs.len()) {
            (0, 1) => "This folder is already bookmarked",
            (0, _) => "These folders are already bookmarked",
            (1, _) => "Bookmark added",
            _ => "Bookmarks added",
        });
    }

    // -- Files ----------------------------------------------------------------------------------

    /// Starts an operation and selects what it made, if its folder is still shown then.
    fn submit_and_select(&self, op: FileOpKind) {
        let pane = self.pane();
        self.ctx.submit_then(op, move |job| {
            let here = pane.location();
            if job.results.iter().any(|r| r.parent() == here.folder()) {
                pane.select_when_there(job.results.clone());
            }
        });
    }

    /// Undoes or redoes, and selects what came back into the folder on screen.
    pub(super) fn undo(&self, redo: bool) {
        let pane = self.pane();
        self.ctx.undo(redo, move |mut arrivals| {
            let here = pane.location();
            arrivals.retain(|p| p.parent() == here.folder());
            if !arrivals.is_empty() {
                pane.select_when_there(arrivals);
            }
        });
    }

    fn create(&self, name: &str, template: Option<PathBuf>, op: fn(PathBuf, Option<PathBuf>) -> FileOpKind) {
        let pane = self.pane();
        let Location::Dir(dir) = pane.location() else { return };
        let (me, name) = (self.clone(), free_name(&pane, name));
        glib::spawn_future_local(async move {
            let title = if matches!(op(PathBuf::new(), None), FileOpKind::Mkdir { .. }) { "New Folder" } else { "New File" };
            let taken = Box::new(move |n: &str| pane.has_name(n));
            let prompt = NamePrompt { title, initial: &name, ok: "Create", whole: false, taken };
            if let Some(name) = dialogs::ask_name(Some(me.as_window()), prompt).await {
                me.submit_and_select(op(dir.join(name), template));
            }
        });
    }

    fn copy(&self) {
        let pane = self.pane();
        if let Location::Archive { .. } = pane.location() {
            let Some((archive, members)) = self.selected_members() else { return };
            let ctx = self.ctx.clone();
            return open::with_members(&self.ctx, archive, members, move |unpacked| ctx.set_clipboard_files(unpacked, false));
        }
        self.ctx.set_clipboard_files(pane.selected_paths(), false);
    }

    fn paste(&self, dir: PathBuf) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let Some(files) = clipboard::read_files().await else { return me.paste_content(dir).await };
            // Cut files that are pasted where they are stay there.
            if files.cut && files.paths.iter().all(|p| p.parent() == Some(&dir)) {
                return me.toast("These items are already here");
            }
            let action = if files.cut { gdk::DragAction::MOVE } else { gdk::DragAction::COPY };
            let (pane, ctx, sources) = (me.pane(), me.ctx.clone(), files.paths.clone());
            me.ctx.transfer(files.paths, Dest::Folder(dir), action, move |job| {
                if files.cut && !job.results.is_empty() {
                    ctx.cut_files_moved(&sources);
                }
                if job.results.iter().any(|r| r.parent() == pane.location().folder()) {
                    pane.select_when_there(job.results.clone());
                }
            });
        });
    }

    /// Makes a file from a picture or text on the clipboard.
    async fn paste_content(&self, dir: PathBuf) {
        let (name, data) = match clipboard::read_image().await {
            Some(png) => ("Pasted Image.png", png.to_vec()),
            None => match clipboard::read_text().await {
                Some(text) => ("Pasted Text.txt", text.into_bytes()),
                None => return self.toast("There is nothing to paste"),
            },
        };
        let pane = self.pane();
        let initial = free_name(&pane, name);
        let taken = Box::new(move |n: &str| pane.has_name(n));
        let prompt = NamePrompt { title: "Paste as New File", initial: &initial, ok: "Create", whole: false, taken };
        let Some(name) = dialogs::ask_name(Some(self.as_window()), prompt).await else { return };
        let stored = self.ctx.new_temp_dir().map(|t| t.join("content"));
        let written = self.ctx.blocking(move || {
            let file = stored.map_err(|e| e.to_string())?;
            std::fs::write(&file, data).map_err(|e| e.to_string())?;
            Ok::<_, String>(file)
        });
        match written.await {
            Some(Ok(file)) => self.submit_and_select(FileOpKind::CreateFile { path: dir.join(name), template: Some(file) }),
            Some(Err(e)) => self.toast(&format!("Could not paste: {e}")),
            None => {}
        }
    }

    fn paste_links(&self) {
        let Location::Dir(dest_dir) = self.pane().location() else { return };
        let me = self.clone();
        glib::spawn_future_local(async move {
            match clipboard::read_files().await {
                Some(files) => me.submit_and_select(FileOpKind::Link { sources: files.paths, dest_dir }),
                None => me.toast("There are no files to link to on the clipboard"),
            }
        });
    }

    fn copy_path(&self) {
        let pane = self.pane();
        let mut list = pane.selected_paths();
        if list.is_empty() {
            list.extend(pane.location().folder().map(Path::to_path_buf));
        }
        let text: Vec<_> = list.iter().map(|p| p.to_string_lossy()).collect();
        clipboard::copy_text(&text.join("\n"));
        self.toast(if list.len() == 1 { "Path copied" } else { "Paths copied" });
    }

    fn rename(&self) {
        let pane = self.pane();
        let selected = pane.selected();
        let [one] = selected.as_slice() else { return self.bulk_rename() };
        let (me, e) = (self.clone(), one.clone());
        glib::spawn_future_local(async move {
            // Results of a search are in other folders than the one shown.
            let dir = e.path.parent().unwrap_or(Path::new("/")).to_path_buf();
            let shown = pane.location().folder() == Some(&dir);
            let taken = Box::new(move |n: &str| shown && pane.has_name(n));
            let prompt = NamePrompt { title: "Rename", initial: &e.name, ok: "Rename", whole: e.is_dir, taken };
            let Some(name) = dialogs::ask_name(Some(me.as_window()), prompt).await else { return };
            if name != e.name {
                me.submit_and_select(FileOpKind::Rename { from: e.path.clone(), to: dir.join(name) });
            }
        });
    }

    fn bulk_rename(&self) {
        let pane = self.pane();
        let mut entries = pane.selected();
        if entries.is_empty() {
            entries = (0..pane.item_count()).filter_map(|i| pane.entry_at(i)).collect();
        }
        if entries.is_empty() {
            return self.toast("There is nothing to rename here");
        }
        dialogs::open_bulk_renamer(&self.ctx, Some(self.as_window()), entries.iter().map(|e| (**e).clone()).collect());
    }

    fn delete(&self) {
        let selected = self.pane().selected();
        if selected.is_empty() {
            return;
        }
        let me = self.clone();
        glib::spawn_future_local(async move {
            let title = format!("Permanently delete {}?", describe(&selected));
            let text = "This cannot be undone.";
            if dialogs::confirm(Some(me.as_window()), &title, text, "Delete", Style::Destructive).await {
                me.ctx.submit(FileOpKind::Delete { targets: paths(&selected) });
            }
        });
    }

    fn empty_trash(&self) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let roots = me.ctx.trash_roots();
            let count = me.ctx.blocking({
                let roots = roots.clone();
                move || roots.iter().filter_map(|r| std::fs::read_dir(r.join("files")).ok()).map(Iterator::count).sum::<usize>()
            });
            let n = match count.await {
                Some(0) | None => return me.toast("The trash is empty"),
                Some(n) => n,
            };
            let text = format!("{} will be deleted permanently. This cannot be undone.", count_items(n));
            if dialogs::confirm(Some(me.as_window()), "Empty the trash?", &text, "Empty Trash", Style::Destructive).await {
                me.ctx.submit(FileOpKind::EmptyTrash { roots });
            }
        });
    }

    fn send_to_other_pane(&self, action: gdk::DragAction) {
        let Some(dest_dir) = self.other_pane().and_then(|p| p.location().folder().map(Path::to_path_buf)) else { return };
        if let Some((archive, members)) = self.selected_members() {
            self.ctx.submit(FileOpKind::ExtractMembers { archive, members, dest_dir, temporary: false });
        } else {
            self.ctx.drop_files(self.pane().selected_paths(), Dest::Folder(dest_dir), action);
        }
    }

    /// Copies or moves what is on the shelf into the folder shown. Copied files stay on it, as
    /// they may be wanted in another place too.
    fn empty_shelf(&self, action: gdk::DragAction) {
        let Location::Dir(dir) = self.pane().location() else { return };
        let me = self.clone();
        glib::spawn_future_local(async move {
            let all = me.ctx.shelf();
            let split = me.ctx.blocking(move || all.into_iter().partition::<Vec<_>, _>(|p| p.symlink_metadata().is_ok()));
            let Some((files, gone)) = split.await else { return };
            if !gone.is_empty() {
                me.ctx.edit_shelf(|list| list.retain(|p| !gone.contains(p)));
                me.toast(&format!("{} on the shelf did not exist any more", count_items(gone.len())));
            }
            if files.is_empty() {
                return;
            }
            let (pane, ctx, sources) = (me.pane(), me.ctx.clone(), files.clone());
            me.ctx.transfer(files, Dest::Folder(dir), action, move |job| {
                if job.results.iter().any(|r| r.parent() == pane.location().folder()) {
                    pane.select_when_there(job.results.clone());
                }
                if action == gdk::DragAction::MOVE {
                    // The shelf follows files that are moved, so they may be on it by either name.
                    let arrived = job.results.clone();
                    glib::spawn_future_local(async move {
                        let left = ctx.blocking(move || sources.into_iter().filter(|p| p.symlink_metadata().is_err()).collect::<Vec<_>>());
                        let left = left.await.unwrap_or_default();
                        ctx.edit_shelf(|list| list.retain(|p| !left.contains(p) && !arrived.contains(p)));
                    });
                }
            });
        });
    }

    fn run_custom_on(&self, id: &str, files: Vec<FileEntry>, dir: PathBuf) {
        let action = self.ctx.actions.borrow().iter().find(|a| a.id == id).cloned();
        let Some(action) = action else { return };
        if !action.matches_selection(&files) {
            return self.toast(&format!("“{}” cannot be used with these items", action.name));
        }
        let ctx = self.ctx.clone();
        glib::spawn_future_local(async move { open::run_action(&ctx, action, dir, files).await });
    }

    /// Runs a custom action with the selected items, or with the folder shown.
    pub(super) fn run_custom(&self, id: &str) {
        let pane = self.pane();
        let Location::Dir(dir) = pane.location() else {
            return self.toast("Custom actions only work in folders");
        };
        let selected = pane.selected();
        if !selected.is_empty() {
            return self.run_custom_on(id, selected.iter().map(|e| (**e).clone()).collect(), dir);
        }
        let (me, id) = (self.clone(), id.to_string());
        glib::spawn_future_local(async move {
            let path = dir.clone();
            if let Some(here) = me.ctx.blocking(move || read_entry(&path)).await.flatten() {
                me.run_custom_on(&id, vec![here], dir);
            }
        });
    }

    fn properties(&self) {
        let pane = self.pane();
        let selected = pane.selected();
        if !selected.is_empty() {
            let on_disk = !matches!(pane.location(), Location::Archive { .. });
            let entries = selected.iter().map(|e| (**e).clone()).collect();
            return dialogs::open_properties_dialog(&self.ctx, Some(self.as_window()), entries, on_disk);
        }
        match pane.location() {
            Location::Dir(path) | Location::Archive { file: path, .. } => self.show_properties_of(path),
            Location::Trash => {}
        }
    }

    pub(crate) fn show_properties_of(&self, path: PathBuf) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let shown = path.clone();
            match me.ctx.blocking(move || read_entry(&path)).await.flatten() {
                Some(e) => dialogs::open_properties_dialog(&me.ctx, Some(me.as_window()), vec![e], true),
                None => me.toast(&format!("{} is not available", shown.display())),
            }
        });
    }

    // -- Archives -------------------------------------------------------------------------------

    /// The archives to extract, and the folder they are in.
    fn archives(&self) -> Option<(Vec<PathBuf>, PathBuf)> {
        let pane = self.pane();
        match pane.location() {
            Location::Archive { file, .. } => {
                let dir = file.parent()?.to_path_buf();
                Some((vec![file], dir))
            }
            Location::Dir(dir) => Some((pane.selected_paths(), dir)),
            Location::Trash => None,
        }
    }

    /// The archive shown and the selected items in it, or all of the folder shown.
    fn selected_members(&self) -> Option<(PathBuf, Vec<String>)> {
        let pane = self.pane();
        let Location::Archive { file, .. } = pane.location() else { return None };
        let mut entries = pane.selected();
        if entries.is_empty() {
            entries = (0..pane.item_count()).filter_map(|i| pane.entry_at(i)).collect();
        }
        let members: Vec<_> = entries.iter().map(|e| e.path.to_string_lossy().into_owned()).collect();
        (!members.is_empty()).then_some((file, members))
    }

    fn compress(&self) {
        let pane = self.pane();
        let selected = pane.selected();
        let Location::Dir(dir) = pane.location() else { return };
        let me = self.clone();
        glib::spawn_future_local(async move {
            let name = match selected.as_slice() {
                [one] if one.is_dir => one.name.clone(),
                [one] => archive_stem(&PathBuf::from(split_name(one.name.as_ref(), false).0)),
                _ => pane.location().title(),
            };
            let text = describe(&selected);
            let taken = move |n: &str| pane.has_name(n);
            if let Some(file) = dialogs::ask_archive(Some(me.as_window()), &text, &name, taken).await {
                me.submit_and_select(FileOpKind::Compress { sources: paths(&selected), archive: dir.join(file) });
            }
        });
    }

    fn choose_folder(&self, start: &Path, then: impl FnOnce(&Self, PathBuf) + 'static) {
        let dialog = gtk4::FileDialog::builder()
            .title("Extract To")
            .accept_label("Extract")
            .modal(true)
            .initial_folder(&gio::File::for_path(start))
            .build();
        let me = self.clone();
        glib::spawn_future_local(async move {
            if let Some(dir) = dialog.select_folder_future(Some(&me.window)).await.ok().and_then(|f| f.path()) {
                then(&me, dir);
            }
        });
    }

    // -- Selection, menu ------------------------------------------------------------------------

    fn select_pattern(&self) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let title = "Select items whose name matches (such as *.jpg; *.png)";
            let prompt = NamePrompt { title, initial: "*", ok: "Select", whole: false, taken: Box::new(|_| false) };
            let Some(pattern) = dialogs::ask_name(Some(me.as_window()), prompt).await else { return };
            let n = me.pane().select_where(|e| matches_patterns(&pattern, &e.name), true);
            if n == 0 {
                me.toast("No name matches this pattern");
            }
        });
    }

    pub(super) fn show_menu(&self, x: f64, y: f64) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let pane = me.pane();
            let dir = pane.location().folder().map(Path::to_path_buf).filter(|_| pane.selected().is_empty());
            let (templates, here) = match dir {
                Some(d) => me.ctx.blocking(move || (menu::templates(), read_entry(&d))).await.unwrap_or_default(),
                None => Default::default(),
            };
            let (location, selected) = (pane.location(), pane.selected());
            let about = PaneMenu {
                location: &location,
                here,
                selected: &selected,
                searching: pane.is_searching(),
                split: me.is_split(),
                templates: &templates,
            };
            let pop = menu::popup(pane.menu_parent(), &menu::pane_menu(&me.ctx, &about), x, y);
            if location.folder().is_some() && !selected.is_empty() && selected.iter().all(|e| e.is_dir) {
                menu::add_color_row(&me.ctx, &pop, paths(&selected));
            }
            pop.popup();
        });
    }

    // -- Typed commands -------------------------------------------------------------------------

    /// Runs a command typed after a colon in the path field.
    pub(super) fn run_command(&self, text: &str) {
        if let Err(problem) = self.try_command(text) {
            self.toast(&problem);
        }
    }

    fn try_command(&self, text: &str) -> Result<(), String> {
        let text = text.trim();
        let (name, arg) = text.split_once(char::is_whitespace).map_or((text, ""), |(n, a)| (n, a.trim()));
        let ctx = &self.ctx;
        let one_of = |ids: &mut dyn Iterator<Item = &'static str>| -> Result<String, String> {
            let ids: Vec<_> = ids.collect();
            let found = ids.iter().find(|i| i.eq_ignore_ascii_case(arg));
            found.map(|i| i.to_string()).ok_or_else(|| format!(":{name} takes one of: {}", ids.join(", ")))
        };
        let number = |from: u32, to: u32| {
            let n = arg.parse::<u32>().ok().filter(|n| (from..=to).contains(n));
            n.ok_or_else(|| format!(":{name} takes a number from {from} to {to}"))
        };
        let run = |command: &str| {
            self.run_action(command);
            Ok(())
        };
        match name {
            "" => Ok(()),
            "q" | "quit" => run("close-window"),
            "split" | "preview" | "terminal" | "sidebar" => run(name),
            "term" => run("terminal"),
            "inspector" => run("preview"),
            "hidden" => run("show-hidden"),
            "vim" => run("vim-mode"),
            "list" | "grid" | "compact" => run(&format!("view-{name}")),
            "mkdir" | "touch" => {
                let Location::Dir(dir) = self.pane().location() else {
                    return Err("New items can only be made in a folder".into());
                };
                if !crate::fs::renamer::is_valid_name(arg) {
                    return Err(format!(":{name} needs a name without a slash"));
                }
                let path = dir.join(arg);
                self.submit_and_select(match name {
                    "mkdir" => FileOpKind::Mkdir { path },
                    _ => FileOpKind::CreateFile { path, template: None },
                });
                Ok(())
            }
            "cd" => {
                self.pane().go(if arg.is_empty() { "~" } else { arg });
                Ok(())
            }
            "rename" => run(if self.pane().selected().is_empty() { "bulk-rename" } else { "rename" }),
            "icons" => {
                let id = one_of(&mut ["thunder", "system"].into_iter())?;
                ctx.set_own_icons(id == "thunder");
                Ok(())
            }
            "opacity" => {
                let v = arg.trim_end_matches('%').parse::<f64>().ok();
                let v = v.map(|v| if v > 1.0 { v / 100.0 } else { v }).filter(|v| (0.45..=1.0).contains(v));
                let v = v.ok_or(":opacity takes a number from 45 to 100")?;
                ctx.change_look(|t| t.opacity = v);
                Ok(())
            }
            "theme" => {
                let id = one_of(&mut themes().map(|t| t.0))?;
                ctx.change_look(|t| t.preset = id);
                Ok(())
            }
            "accent" => {
                let id = one_of(&mut ACCENTS.iter().map(|a| a.0))?;
                ctx.change_look(|t| t.accent = id);
                Ok(())
            }
            "radius" => {
                let n = number(0, 14)?;
                ctx.change_look(|t| t.corner_radius = n);
                Ok(())
            }
            "font" => {
                let n = number(11, 16)?;
                ctx.change_look(|t| t.font_size = n);
                Ok(())
            }
            "folder-color" => {
                let id = one_of(&mut std::iter::once("system").chain(FOLDER_SWATCHES.iter().map(|s| s.id)))?;
                ctx.set_default_folder_color(&id);
                Ok(())
            }
            "sort" => {
                let (column, order) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
                let names = || Column::ALL.map(Column::id).join(", ");
                let column = parse_sort_column(column).ok_or_else(|| format!(":sort takes one of: name, {}", names()))?;
                let order = match order.trim() {
                    "" | "asc" => SortOrder::Ascending,
                    "desc" => SortOrder::Descending,
                    _ => return Err(":sort takes asc or desc after the column".into()),
                };
                self.pane().set_sort((column, order));
                Ok(())
            }
            "sync-term" => {
                self.terminal.sync_dir(&self.pane().location().nearest_folder());
                Ok(())
            }
            "open-with" => run("open-with-other"),
            // Every other command can be used by its name too.
            other if COMMANDS.iter().any(|c| c.action == other) => run(other),
            other => Err(format!("There is no command “{other}”. Press F1 for a list.")),
        }
    }
}

/// Makes a file unpacked from an archive read-only, so that nobody edits a copy that will be
/// gone later, and reads it.
fn open_copy(path: &Path) -> Option<FileEntry> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_file() {
        let mode = meta.permissions().mode() & 0o555;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    read_entry(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn several_patterns_can_be_given() {
        assert!(matches_patterns("*.jpg; *.png", "a.PNG"));
        assert!(!matches_patterns("*.jpg; *.png", "a.txt"));
        assert!(matches_patterns("report", "My Report 3.pdf"));
        assert!(!matches_patterns(" ; ", "a"));
    }
}
