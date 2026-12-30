// src/ui/dnd.rs — Dropping files onto folders, tabs, breadcrumbs, bookmarks and the trash
use std::path::{Path, PathBuf};

use gtk4::prelude::*;
use gtk4::{gdk, glib, DropTarget, Widget};

use crate::fs::ops::{FileOpKind, JobProgress};
use crate::fs::util::is_same_or_inside;
use crate::ui::context::AppContext;

/// Where dropped files go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dest {
    Folder(PathBuf),
    Trash,
}

pub fn paths_of(list: &gdk::FileList) -> Vec<PathBuf> {
    list.files().iter().filter_map(|f| f.path()).collect()
}

impl AppContext {
    /// The mount point a path is on, from the known mounts; does not touch the disk.
    fn volume_of(&self, path: &Path) -> PathBuf {
        let mounts = self.runtime.mounts.snapshot().into_iter().map(|m| m.mount_point);
        mounts.filter(|m| path.starts_with(m)).max_by_key(|m| m.as_os_str().len()).unwrap_or_else(|| "/".into())
    }

    /// What a drop would do; empty if it makes no sense.
    /// Files are moved within a volume and copied to another one, unless a key says otherwise.
    fn drop_action(&self, files: Option<&[PathBuf]>, dest: &Dest, allowed: gdk::DragAction) -> gdk::DragAction {
        let none = gdk::DragAction::empty();
        let dir = match dest {
            Dest::Trash => return if allowed.contains(gdk::DragAction::MOVE) { gdk::DragAction::MOVE } else { none },
            Dest::Folder(d) => d,
        };
        let single = [gdk::DragAction::COPY, gdk::DragAction::MOVE, gdk::DragAction::LINK].into_iter().find(|a| *a == allowed);
        let Some(files) = files else {
            return single.unwrap_or(allowed & gdk::DragAction::COPY);
        };
        if files.is_empty() || files.iter().any(|f| dir.starts_with(f)) {
            return none;
        }
        let already_there = files.iter().all(|f| f.parent() == Some(dir));
        let action = single.unwrap_or_else(|| {
            let volume = self.volume_of(dir);
            let same = files.iter().all(|f| self.volume_of(f) == volume);
            let wanted = if same { gdk::DragAction::MOVE } else { gdk::DragAction::COPY };
            if allowed.contains(wanted) { wanted } else { allowed & gdk::DragAction::COPY }
        });
        // Moving something to where it already is would only get in the way of a slightly
        // shaky click.
        if action == gdk::DragAction::MOVE && already_there { none } else { action }
    }

    pub fn drop_files(&self, files: Vec<PathBuf>, dest: Dest, action: gdk::DragAction) {
        self.transfer(files, dest, action, |_| {});
    }

    /// Copies, moves or links files, and calls `done` when that has ended.
    pub fn transfer(&self, files: Vec<PathBuf>, dest: Dest, action: gdk::DragAction, done: impl FnOnce(&JobProgress) + 'static) {
        let op = match dest {
            Dest::Trash => FileOpKind::Trash { targets: files, trash_root: self.xdg.trash_dir.clone() },
            Dest::Folder(dest_dir) => {
                if files.iter().any(|f| is_same_or_inside(&dest_dir, f)) {
                    return self.jobs.toast("A folder cannot be put into itself");
                }
                let in_trash = |f: &PathBuf| crate::fs::trash::split_trash_path(f).is_some();
                match action {
                    gdk::DragAction::LINK => FileOpKind::Link { sources: files, dest_dir },
                    gdk::DragAction::MOVE if !files.iter().any(in_trash) => FileOpKind::Move { sources: files, dest_dir },
                    _ => FileOpKind::Copy { sources: files, dest_dir },
                }
            }
        };
        self.submit_then(op, done);
    }
}

/// Lets files be dropped on a widget. `dest` says where files at a point would go.
pub fn drop_target(ctx: &AppContext, dest: impl Fn(&Widget, f64, f64) -> Option<Dest> + 'static) -> DropTarget {
    let target = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY | gdk::DragAction::MOVE | gdk::DragAction::LINK);
    // Without the file names, a drop onto the same folder cannot be told from a useful one.
    target.set_preload(true);
    let choose = {
        let ctx = ctx.clone();
        move |t: &DropTarget, x: f64, y: f64| -> Option<(Dest, gdk::DragAction)> {
            let dest = dest(&t.widget()?, x, y)?;
            let files = t.value().and_then(|v| v.get::<gdk::FileList>().ok()).map(|l| paths_of(&l));
            let allowed = t.current_drop().map_or(t.actions(), |d| d.actions());
            let action = ctx.drop_action(files.as_deref(), &dest, allowed);
            Some((dest, action))
        }
    };
    let choose = std::rc::Rc::new(choose);
    let highlight = |t: &DropTarget, on: bool| {
        if let Some(w) = t.widget() {
            if on { w.add_css_class("thunder-drop") } else { w.remove_css_class("thunder-drop") }
        }
    };
    {
        let choose = choose.clone();
        target.connect_enter(move |t, x, y| {
            let action = choose(t, x, y).map_or(gdk::DragAction::empty(), |c| c.1);
            highlight(t, !action.is_empty());
            action
        });
    }
    {
        let choose = choose.clone();
        target.connect_motion(move |t, x, y| {
            let action = choose(t, x, y).map_or(gdk::DragAction::empty(), |c| c.1);
            highlight(t, !action.is_empty());
            action
        });
    }
    target.connect_leave(move |t| highlight(t, false));
    let ctx = ctx.clone();
    target.connect_drop(move |t, value, x, y| {
        let chosen = choose(t, x, y);
        // GTK does not say that the pointer left when files are dropped, but it is all the same
        // for whoever marked something.
        t.emit_by_name::<()>("leave", &[]);
        let (Some((dest, action)), Ok(list)) = (chosen, value.get::<gdk::FileList>()) else { return false };
        let files = paths_of(&list);
        if action.is_empty() || files.is_empty() {
            return false;
        }
        ctx.drop_files(files, dest, action);
        true
    });
    target
}

/// Shows the picture of a dragged item under the pointer, and how many there are if it is
/// not the only one.
pub fn show_dragged(drag: &gdk::Drag, picture: &gdk::Paintable, n: u64) {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    row.add_css_class("thunder-drag");
    row.append(&gtk4::Image::builder().paintable(picture).pixel_size(picture.intrinsic_width().clamp(24, 48)).build());
    if n > 1 {
        row.append(&gtk4::Label::builder().label(n.to_string()).valign(gtk4::Align::End).build());
    }
    // The drag source sets its own picture once its handlers have run.
    let drag = drag.clone();
    glib::idle_add_local_once(move || {
        if let Ok(icon) = gtk4::DragIcon::for_drag(&drag).downcast::<gtk4::DragIcon>() {
            icon.set_child(Some(&row));
        }
    });
}
