// src/ui/file_object.rs — GObject wrapper backing virtualized GtkColumnView / GtkGridView
use std::cell::RefCell;

use gtk4::gdk;
use gtk4::glib;
use gtk4::subclass::prelude::*;

use crate::fs::{format_bytes, format_timestamp, FileEntry};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ThunderFileObject {
        pub entry: RefCell<Option<FileEntry>>,
        pub thumbnail: RefCell<Option<gdk::MemoryTexture>>,
        pub thumb_requested: RefCell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ThunderFileObject {
        const NAME: &'static str = "ThunderFileObject";
        type Type = super::ThunderFileObject;
        type ParentType = glib::Object;
    }

    impl ObjectImpl for ThunderFileObject {}
}

glib::wrapper! {
    pub struct ThunderFileObject(ObjectSubclass<imp::ThunderFileObject>);
}

impl ThunderFileObject {
    pub fn new(entry: FileEntry) -> Self {
        let obj: Self = glib::Object::new();
        obj.imp().entry.replace(Some(entry));
        obj
    }

    pub fn entry(&self) -> FileEntry {
        self.imp()
            .entry
            .borrow()
            .clone()
            .expect("ThunderFileObject always holds a FileEntry")
    }

    pub fn name(&self) -> String {
        self.imp()
            .entry
            .borrow()
            .as_ref()
            .map(|e| e.name.clone())
            .unwrap_or_default()
    }

    pub fn size_display(&self) -> String {
        let borrow = self.imp().entry.borrow();
        match borrow.as_ref() {
            Some(e) if e.is_dir => "—".into(),
            Some(e) => format_bytes(e.size_bytes),
            None => String::new(),
        }
    }

    pub fn modified_display(&self) -> String {
        self.imp()
            .entry
            .borrow()
            .as_ref()
            .map(|e| format_timestamp(e.modified_ts))
            .unwrap_or_default()
    }

    pub fn type_display(&self) -> String {
        self.imp()
            .entry
            .borrow()
            .as_ref()
            .map(|e| e.display_type().to_string())
            .unwrap_or_default()
    }

    pub fn thumbnail(&self) -> Option<gdk::MemoryTexture> {
        self.imp().thumbnail.borrow().clone()
    }

    pub fn set_thumbnail(&self, tex: gdk::MemoryTexture) {
        self.imp().thumbnail.replace(Some(tex));
    }

    pub fn mark_thumb_requested(&self) -> bool {
        let mut req = self.imp().thumb_requested.borrow_mut();
        if *req {
            false
        } else {
            *req = true;
            true
        }
    }
}
