// src/ui/file_object.rs — GObject wrapper around a FileEntry for the list models
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;

use crate::fs::FileEntry;

/// Facts about an item that only some listings have.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Origin {
    /// Folder of a search result, or the original path of an item in the trash.
    pub location: String,
    /// When an item in the trash was deleted.
    pub deleted: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChildCount {
    #[default]
    Unknown,
    Requested,
    Known(usize),
}

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::ThunderFileObject)]
    pub struct ThunderFileObject {
        /// Goes up whenever something a cell shows has changed.
        #[property(get)]
        pub revision: Cell<u32>,
        pub entry: RefCell<Option<Rc<FileEntry>>>,
        pub origin: RefCell<Option<Box<Origin>>>,
        pub thumbnail: RefCell<Option<gdk::Texture>>,
        /// Size in pixels the thumbnail was last asked for in, 0 if never.
        pub thumbnail_px: Cell<u32>,
        /// How many cells show this item right now.
        pub shown: Cell<u32>,
        pub child_count: Cell<ChildCount>,
        pub retry_scheduled: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ThunderFileObject {
        const NAME: &'static str = "ThunderFileObject";
        type Type = super::ThunderFileObject;
    }

    #[glib::derived_properties]
    impl ObjectImpl for ThunderFileObject {}
}

glib::wrapper! {
    pub struct ThunderFileObject(ObjectSubclass<imp::ThunderFileObject>);
}

impl ThunderFileObject {
    pub fn new(entry: FileEntry) -> Self {
        let obj: Self = glib::Object::new();
        obj.imp().entry.replace(Some(Rc::new(entry)));
        obj
    }

    pub fn with_origin(entry: FileEntry, origin: Origin) -> Self {
        let obj = Self::new(entry);
        obj.imp().origin.replace(Some(Box::new(origin)));
        obj
    }

    pub fn entry(&self) -> Rc<FileEntry> {
        self.imp().entry.borrow().clone().expect("ThunderFileObject always holds a FileEntry")
    }

    /// Reads the entry without touching its reference count; used while sorting.
    pub fn with_entry<R>(&self, f: impl FnOnce(&FileEntry) -> R) -> R {
        f(self.imp().entry.borrow().as_ref().expect("ThunderFileObject always holds a FileEntry"))
    }

    /// Like `with_entry`, with what else is known about the item.
    pub fn with_item<R>(&self, f: impl FnOnce(&FileEntry, Option<&Origin>) -> R) -> R {
        self.with_entry(|e| f(e, self.imp().origin.borrow().as_deref()))
    }

    pub fn origin(&self) -> Origin {
        self.imp().origin.borrow().as_deref().cloned().unwrap_or_default()
    }

    /// Replaces the entry after the file changed.
    pub fn set_entry(&self, entry: FileEntry) {
        let imp = self.imp();
        let old = imp.entry.replace(Some(Rc::new(entry)));
        let new = self.entry();
        if old.is_none_or(|o| o.modified_ts != new.modified_ts || o.size_bytes != new.size_bytes) {
            // The old thumbnail stays visible until the new one is ready.
            imp.thumbnail_px.set(0);
            imp.child_count.set(ChildCount::Unknown);
        }
        self.touch();
    }

    /// Makes the cells showing this item draw it again.
    pub fn touch(&self) {
        self.imp().revision.set(self.imp().revision.get().wrapping_add(1));
        self.notify_revision();
    }

    pub fn thumbnail(&self) -> Option<gdk::Texture> {
        self.imp().thumbnail.borrow().clone()
    }

    pub fn set_thumbnail(&self, tex: Option<gdk::Texture>) {
        self.imp().thumbnail.replace(tex);
        self.touch();
    }

    /// Whether a thumbnail of at least `px` pixels still has to be asked for.
    pub fn needs_thumbnail(&self, px: u32) -> bool {
        self.imp().thumbnail_px.get() < px
    }

    pub fn mark_thumbnail_requested(&self, px: u32) {
        self.imp().thumbnail_px.set(px);
    }

    /// Forgets the thumbnail of an item that is off screen; it is asked for again when shown.
    pub fn drop_thumbnail(&self) {
        self.imp().thumbnail.replace(None);
        self.imp().thumbnail_px.set(0);
    }

    pub fn is_shown(&self) -> bool {
        self.imp().shown.get() > 0
    }

    /// Counts the cells that show this item.
    pub fn set_shown(&self, shown: bool) {
        let n = &self.imp().shown;
        n.set(if shown { n.get() + 1 } else { n.get().saturating_sub(1) });
    }

    pub fn child_count(&self) -> ChildCount {
        self.imp().child_count.get()
    }

    pub fn set_child_count(&self, count: ChildCount) {
        self.imp().child_count.set(count);
    }

    /// Draws the item again in a few seconds, once a file being written may be complete.
    pub fn touch_later(&self) {
        if self.imp().retry_scheduled.replace(true) {
            return;
        }
        let weak = self.downgrade();
        glib::timeout_add_seconds_local_once(3, move || {
            if let Some(obj) = weak.upgrade() {
                obj.imp().retry_scheduled.set(false);
                obj.touch();
            }
        });
    }
}
