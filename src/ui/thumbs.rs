// src/ui/thumbs.rs — Loads thumbnails and folder item counts for the items on screen
use std::cell::{Cell, RefCell};
use std::path::Path;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;

use crate::runtime::RuntimeHub;
use crate::ui::context::AppContext;
use crate::ui::file_object::{ChildCount, ThunderFileObject};

/// A little more than the engine's workers, so that they never wait for the main thread.
const PARALLEL: usize = 6;

#[derive(Clone, Copy, PartialEq)]
enum Want {
    Thumbnail(u32),
    Count { hidden: bool },
}

struct Task {
    obj: ThunderFileObject,
    /// The cell that asked. Once it shows something else, the result is not needed any more.
    cell: glib::WeakRef<super::cells::FileCell>,
    want: Want,
}

/// Work for visible items. The latest request comes first: it is what the user looks at.
pub struct ThumbQueue {
    runtime: RuntimeHub,
    waiting: RefCell<Vec<Task>>,
    active: Cell<usize>,
}

impl ThumbQueue {
    pub fn new(runtime: RuntimeHub) -> Self {
        Self { runtime, waiting: RefCell::default(), active: Cell::new(0) }
    }
}

pub fn texture_from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> gdk::Texture {
    let bytes = glib::Bytes::from_owned(rgba);
    gdk::MemoryTexture::new(width as i32, height as i32, gdk::MemoryFormat::R8g8b8a8, &bytes, width as usize * 4).upcast()
}

impl AppContext {
    /// Asks for a thumbnail that fits into `px` pixels, unless there is one already.
    pub fn want_thumbnail(&self, cell: &super::cells::FileCell, obj: &ThunderFileObject, px: u32) {
        let entry = obj.entry();
        if !self.cfg.thumbnails_enabled || !entry.supports_thumbnail() || !obj.needs_thumbnail(px) || self.is_slow(&entry.path) {
            return;
        }
        obj.mark_thumbnail_requested(px);
        self.queue(cell, obj, Want::Thumbnail(px));
    }

    pub fn want_child_count(&self, cell: &super::cells::FileCell, obj: &ThunderFileObject, hidden: bool) {
        if !self.cfg.folder_item_counts || obj.child_count() != ChildCount::Unknown || self.is_slow(&obj.entry().path) {
            return;
        }
        obj.set_child_count(ChildCount::Requested);
        self.queue(cell, obj, Want::Count { hidden });
    }

    fn is_slow(&self, path: &Path) -> bool {
        self.runtime.mounts.is_remote_path(path)
    }

    fn queue(&self, cell: &super::cells::FileCell, obj: &ThunderFileObject, want: Want) {
        self.thumbs.waiting.borrow_mut().push(Task { obj: obj.clone(), cell: cell.downgrade(), want });
        self.run_thumbs();
    }

    fn run_thumbs(&self) {
        while self.thumbs.active.get() < PARALLEL {
            let Some(task) = self.thumbs.waiting.borrow_mut().pop() else { return };
            if !task.cell.upgrade().is_some_and(|c| c.item().as_ref() == Some(&task.obj)) {
                match task.want {
                    Want::Thumbnail(_) => task.obj.mark_thumbnail_requested(0),
                    Want::Count { .. } => task.obj.set_child_count(ChildCount::Unknown),
                }
                continue;
            }
            self.thumbs.active.set(self.thumbs.active.get() + 1);
            let ctx = self.clone();
            glib::spawn_future_local(async move {
                ctx.run_thumb_task(task).await;
                ctx.thumbs.active.set(ctx.thumbs.active.get() - 1);
                ctx.run_thumbs();
            });
        }
    }

    async fn run_thumb_task(&self, task: Task) {
        let entry = task.obj.entry();
        let path = entry.path.clone();
        match task.want {
            Want::Thumbnail(px) => {
                let engine = self.thumbs.runtime.thumbs.clone();
                let result = self.thumbs.runtime.spawn(async move { engine.request_sized(path, px).await }).await;
                // The file may have changed meanwhile, and then a new request is on its way.
                if task.obj.entry().modified_ts != entry.modified_ts {
                    return;
                }
                match result {
                    Ok(Ok(img)) => task.obj.set_thumbnail(Some(texture_from_rgba(img.width, img.height, img.rgba))),
                    // Probably still being written or downloaded.
                    _ if entry.modified_ts + 5 > glib::real_time() / 1_000_000 => {
                        task.obj.mark_thumbnail_requested(0);
                        task.obj.touch_later();
                    }
                    _ => {}
                }
            }
            Want::Count { hidden } => {
                use std::os::unix::ffi::OsStrExt;
                let count = self.blocking(move || {
                    let names = std::fs::read_dir(path).ok()?.flatten().map(|e| e.file_name());
                    Some(names.filter(|n| hidden || !n.as_bytes().starts_with(b".")).count())
                });
                if let Some(Some(n)) = count.await {
                    task.obj.set_child_count(ChildCount::Known(n));
                    task.obj.touch();
                }
            }
        }
    }
}
