// src/ui/cells.rs — The widget that shows one file in any of the views
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{gdk, glib, pango, Align, Image, Label, ListItem, Orientation, Overlay};

use crate::fs::{format_bytes, format_mode, format_recent, format_timestamp, FileEntry, FileKind, UNKNOWN_TIME};
use crate::ui::context::AppContext;
use crate::ui::file_object::{ChildCount, ThunderFileObject};
use crate::ui::icons::Fill;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    /// Icon and name in the list view.
    Name,
    /// Large icon above the name.
    Grid,
    /// Small icon beside the name, in columns.
    Compact,
    Text(Column),
}

/// Columns of the list view besides the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Size,
    Type,
    Modified,
    Permissions,
    Location,
    Deleted,
}

impl Column {
    pub const ALL: [Column; 6] =
        [Column::Location, Column::Size, Column::Type, Column::Modified, Column::Deleted, Column::Permissions];

    pub fn id(self) -> &'static str {
        match self {
            Column::Size => "size",
            Column::Type => "type",
            Column::Modified => "modified",
            Column::Permissions => "permissions",
            Column::Location => "location",
            Column::Deleted => "deleted",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Column::Size => "Size",
            Column::Type => "Type",
            Column::Modified => "Modified",
            Column::Permissions => "Permissions",
            Column::Location => "Location",
            Column::Deleted => "Deleted",
        }
    }

    pub fn width(self) -> i32 {
        match self {
            Column::Size => 98,
            Column::Type => 130,
            Column::Modified | Column::Deleted => 134,
            Column::Permissions => 110,
            Column::Location => 260,
        }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FileCell {
        pub ctx: OnceCell<AppContext>,
        pub kind: Cell<Option<CellKind>>,
        pub icon: OnceCell<Image>,
        pub emblem: OnceCell<Image>,
        pub label: OnceCell<Label>,
        pub icon_px: Cell<i32>,
        pub show_hidden: Cell<bool>,
        /// Size of the largest file in the list, for the bars in the size column.
        pub largest: OnceCell<Rc<Cell<u64>>>,
        pub item: RefCell<Option<ThunderFileObject>>,
        pub handler: RefCell<Option<glib::SignalHandlerId>>,
        pub list_item: glib::WeakRef<ListItem>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileCell {
        const NAME: &'static str = "ThunderFileCell";
        type Type = super::FileCell;
        type ParentType = gtk4::Box;
    }

    impl ObjectImpl for FileCell {}
    impl WidgetImpl for FileCell {
        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            self.draw_size_bar(snapshot);
            self.parent_snapshot(snapshot);
        }
    }

    impl FileCell {
        /// Shows behind the number how large the file is, compared to the largest one in the list.
        fn draw_size_bar(&self, snapshot: &gtk4::Snapshot) {
            if self.kind.get() != Some(CellKind::Text(Column::Size)) {
                return;
            }
            let size = self.item.borrow().as_ref().map_or(0, |o| o.with_entry(|e| if e.is_dir { 0 } else { e.size_bytes }));
            let largest = self.largest.get().map_or(0, |l| l.get());
            let (w, h) = (self.obj().width() as f32, self.obj().height() as f32);
            let wide = (w as f64 * size as f64 / largest.max(1) as f64).min(w as f64) as f32;
            if wide >= 1.0 {
                let color = self.obj().color().with_alpha(0.16);
                snapshot.append_color(&color, &gtk4::graphene::Rect::new(0.0, 0.0, wide.round(), h));
            }
        }
    }

    impl BoxImpl for FileCell {}
}

glib::wrapper! {
    pub struct FileCell(ObjectSubclass<imp::FileCell>)
        @extends gtk4::Box, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Orientable;
}

impl FileCell {
    pub fn new(ctx: &AppContext, kind: CellKind, icon_px: i32, show_hidden: bool, largest: &Rc<Cell<u64>>) -> Self {
        let cell: Self = glib::Object::new();
        let imp = cell.imp();
        let _ = imp.ctx.set(ctx.clone());
        imp.kind.set(Some(kind));
        imp.icon_px.set(icon_px);
        imp.show_hidden.set(show_hidden);
        let _ = imp.largest.set(largest.clone());

        let label = Label::new(None);
        if let CellKind::Text(column) = kind {
            label.set_xalign(if column == Column::Size { 1.0 } else { 0.0 });
            label.set_hexpand(true);
            label.set_ellipsize(if column == Column::Location { pango::EllipsizeMode::Start } else { pango::EllipsizeMode::End });
            label.add_css_class("thunder-detail");
        } else {
            let icon = Image::builder().pixel_size(icon_px).build();
            let emblem = Image::from_icon_name("emblem-symbolic-link");
            emblem.set_pixel_size((icon_px / 3).clamp(10, 32));
            emblem.set_halign(Align::End);
            emblem.set_valign(Align::End);
            let overlay = Overlay::builder().child(&icon).halign(Align::Center).valign(Align::Center).build();
            overlay.add_overlay(&emblem);
            cell.append(&overlay);
            let _ = imp.icon.set(icon);
            let _ = imp.emblem.set(emblem);

            match kind {
                CellKind::Grid => {
                    cell.set_orientation(Orientation::Vertical);
                    cell.set_spacing(6);
                    cell.set_halign(Align::Center);
                    cell.set_valign(Align::Start);
                    cell.add_css_class("thunder-grid-card");
                    label.set_wrap(true);
                    label.set_wrap_mode(pango::WrapMode::WordChar);
                    // A hyphen that is not part of the name would be misleading.
                    let whole = pango::AttrList::new();
                    whole.insert(pango::AttrInt::new_insert_hyphens(false));
                    label.set_attributes(Some(&whole));
                    label.set_lines(3);
                    label.set_justify(gtk4::Justification::Center);
                    let chars = (icon_px / 7).clamp(11, 30);
                    label.set_width_chars(chars);
                    label.set_max_width_chars(chars);
                }
                _ => {
                    cell.set_spacing(8);
                    label.set_xalign(0.0);
                    label.set_hexpand(true);
                    if kind == CellKind::Compact {
                        cell.add_css_class("thunder-compact-card");
                        label.set_width_chars(22);
                        label.set_max_width_chars(22);
                    }
                }
            }
            label.set_ellipsize(if kind == CellKind::Grid { pango::EllipsizeMode::End } else { pango::EllipsizeMode::Middle });
            // The whole name is shown on hover only where it is cut off, so that no bubble covers
            // the context menu of a name that can already be read.
            cell.set_has_tooltip(true);
            cell.connect_query_tooltip(glib::clone!(
                #[weak]
                label,
                #[upgrade_or]
                false,
                move |_, _, _, _, tooltip| {
                    let cut = label.layout().is_ellipsized();
                    if cut {
                        tooltip.set_text(Some(&label.text()));
                    }
                    cut
                }
            ));
        }
        cell.append(&label);
        let _ = imp.label.set(label);
        cell
    }

    pub fn item(&self) -> Option<ThunderFileObject> {
        self.imp().item.borrow().clone()
    }

    /// Place of the shown item in the model.
    pub fn position(&self) -> Option<u32> {
        self.imp().list_item.upgrade().map(|l| l.position()).filter(|p| *p != gtk4::INVALID_LIST_POSITION)
    }

    /// Whether it shows the icon and the name, and not only a detail.
    pub fn has_icon(&self) -> bool {
        self.imp().icon.get().is_some()
    }

    /// Whether a horizontal position in the cell is on the icon or the name, and not after it.
    pub fn is_picture_or_name(&self, x: f32) -> bool {
        let Some(label) = self.imp().label.get() else { return false };
        let Some(b) = label.compute_bounds(self) else { return false };
        let (left, right) = (label.layout_offsets().0 as f32, label.layout().pixel_size().0 as f32);
        if self.orientation() == Orientation::Vertical { true } else { x <= b.x() + left + right }
    }

    pub fn is_selected(&self) -> bool {
        self.imp().list_item.upgrade().is_some_and(|l| l.is_selected())
    }

    pub fn bind(&self, list_item: &ListItem) {
        self.unbind();
        let imp = self.imp();
        let Some(obj) = list_item.item().and_downcast::<ThunderFileObject>() else { return };
        imp.list_item.set(Some(list_item));
        let weak = self.downgrade();
        let id = obj.connect_revision_notify(move |_| {
            if let Some(cell) = weak.upgrade() {
                cell.refresh();
            }
        });
        imp.handler.replace(Some(id));
        imp.item.replace(Some(obj.clone()));
        obj.set_shown(true);
        if imp.kind.get().is_some_and(|k| !matches!(k, CellKind::Text(_))) {
            list_item.set_accessible_label(&obj.entry().name);
        }
        self.refresh();
    }

    pub fn unbind(&self) {
        let imp = self.imp();
        let old = imp.item.take();
        if let (Some(obj), Some(id)) = (old, imp.handler.take()) {
            obj.disconnect(id);
            obj.set_shown(false);
        }
        imp.list_item.set(None);
    }

    /// Shows the item's current state.
    pub fn refresh(&self) {
        let imp = self.imp();
        let (Some(obj), Some(ctx), Some(label), Some(kind)) = (self.item(), imp.ctx.get(), imp.label.get(), imp.kind.get()) else {
            return;
        };
        let entry = obj.entry();
        if let CellKind::Text(column) = kind {
            if column == Column::Size && entry.is_dir {
                ctx.want_child_count(self, &obj, imp.show_hidden.get());
            }
            let text = column_text(column, &obj, &entry);
            label.set_tooltip_text(match column {
                Column::Location => Some(text.clone()),
                Column::Modified if !text.is_empty() => Some(format_timestamp(entry.modified_ts)),
                _ => None,
            }.as_deref());
            label.set_text(&text);
            self.queue_draw();
            return;
        }

        // A line break in a file name must not change the height of the row.
        label.set_text(&entry.name.replace(['\n', '\r'], "␤"));
        for (class, on) in [("thunder-cut", ctx.clipboard.is_cut(&entry.path)), ("thunder-hidden", entry.is_hidden)] {
            if on {
                self.add_css_class(class);
            } else {
                self.remove_css_class(class);
            }
        }
        let (Some(icon), Some(emblem)) = (imp.icon.get(), imp.emblem.get()) else { return };
        emblem.set_visible(matches!(entry.kind, FileKind::Symlink | FileKind::BrokenSymlink));
        let px = (imp.icon_px.get() * self.scale_factor()).max(16) as u32;
        let fill = match obj.child_count() {
            ChildCount::Known(n) => Fill::of(n),
            _ => Fill::Closed,
        };
        if entry.is_dir && ctx.own_icons() {
            ctx.want_child_count(self, &obj, imp.show_hidden.get());
        }
        if let Some(tex) = obj.thumbnail().filter(|_| !entry.is_dir) {
            icon.set_paintable(Some(&tex));
        } else if let Some(tex) = ctx.picture(&entry, fill, imp.icon_px.get(), px) {
            icon.set_paintable(Some(&tex));
        } else {
            icon.set_from_gicon(&ctx.icon_for(&entry));
        }
        ctx.want_thumbnail(self, &obj, px);
    }
}

/// Text for a column of the list view.
pub fn column_text(column: Column, obj: &ThunderFileObject, entry: &FileEntry) -> String {
    match column {
        Column::Size if entry.is_dir => match obj.child_count() {
            ChildCount::Known(1) => "1 item".into(),
            ChildCount::Known(n) => format!("{n} items"),
            _ => String::new(),
        },
        Column::Size => format_bytes(entry.size_bytes),
        Column::Type => entry.display_type().to_string(),
        Column::Modified if entry.modified_ts == UNKNOWN_TIME => String::new(),
        Column::Modified => format_recent(entry.modified_ts, glib::real_time() / 1_000_000),
        Column::Permissions => format_mode(entry.mode),
        Column::Location => obj.origin().location,
        Column::Deleted => obj.origin().deleted,
    }
}

/// The cell at a point of a list or grid view; empty space gives none.
pub fn cell_at(view: &gtk4::Widget, x: f64, y: f64) -> Option<FileCell> {
    let mut w = view.pick(x, y, gtk4::PickFlags::DEFAULT)?;
    while !matches!(w.css_name().as_str(), "row" | "cell" | "child") {
        if &w == view {
            return None;
        }
        w = w.parent()?;
    }
    first_cell(&w)
}

/// The first file cell in a widget tree.
pub fn first_cell(w: &gtk4::Widget) -> Option<FileCell> {
    if let Some(c) = w.downcast_ref::<FileCell>() {
        return Some(c.clone());
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        if let Some(found) = first_cell(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

/// A factory that fills a view with `FileCell`s.
pub fn factory(ctx: &AppContext, kind: CellKind, icon_px: i32, show_hidden: bool, largest: &Rc<Cell<u64>>) -> gtk4::SignalListItemFactory {
    let f = gtk4::SignalListItemFactory::new();
    let (ctx, largest) = (ctx.clone(), largest.clone());
    f.connect_setup(move |_, item| {
        if let Some(item) = item.downcast_ref::<ListItem>() {
            item.set_child(Some(&FileCell::new(&ctx, kind, icon_px, show_hidden, &largest)));
        }
    });
    let cell = |item: &glib::Object| {
        let item = item.downcast_ref::<ListItem>()?.clone();
        let cell = item.child().and_downcast::<FileCell>()?;
        Some((item, cell))
    };
    f.connect_bind(move |_, item| {
        if let Some((item, c)) = cell(item) {
            c.bind(&item);
        }
    });
    f.connect_unbind(move |_, item| {
        if let Some((_, c)) = cell(item) {
            c.unbind();
        }
    });
    f
}

/// A picture for dragging: the icon of the item under the pointer.
pub fn drag_picture(cell: &FileCell) -> Option<gdk::Paintable> {
    let icon = cell.imp().icon.get()?;
    if let Some(picture) = icon.paintable() {
        return Some(picture.current_image());
    }
    let theme = gtk4::IconTheme::for_display(&WidgetExt::display(cell));
    let (px, scale) = (icon.pixel_size().clamp(24, 48), icon.scale_factor());
    Some(theme.lookup_by_gicon(&icon.gicon()?, px, scale, icon.direction(), gtk4::IconLookupFlags::empty()).upcast())
}
