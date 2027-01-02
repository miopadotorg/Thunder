// src/ui/shelf.rs — A place to put files aside, until they are copied or moved somewhere together
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    gdk, glib, Align, Box as GtkBox, Button, DragSource, DropControllerMotion, DropTarget, Image, Label, Orientation,
    ScrolledWindow, Widget,
};

use crate::fs::ops::count_items;
use crate::fs::util::display_name;
use crate::ui::clipboard::files_provider;
use crate::ui::context::AppContext;
use crate::ui::dnd::paths_of;

/// More items than this are counted, but not shown one by one.
const SHOWN: usize = 40;

/// The strip at the bottom of a window. All windows show the same shelf.
pub struct Shelf {
    pub widget: GtkBox,
    ctx: AppContext,
    title: Label,
    items: GtkBox,
    buttons: GtkBox,
    on_show: Box<dyn Fn(PathBuf)>,
}

fn is_files(drop: Option<gdk::Drop>) -> bool {
    drop.is_some_and(|d| d.formats().contains_type(gdk::FileList::static_type()))
}

impl Shelf {
    /// `window` is watched for files being dragged, and `on_show` is called with an item to show.
    pub fn new(ctx: &AppContext, window: &impl IsA<Widget>, on_show: impl Fn(PathBuf) + 'static) -> Rc<Self> {
        let widget = GtkBox::new(Orientation::Horizontal, 10);
        widget.add_css_class("thunder-shelf");
        let title = Label::new(None);
        let items = GtkBox::new(Orientation::Horizontal, 4);
        let scroll = ScrolledWindow::builder()
            .hexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::External)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .child(&items)
            .build();
        let buttons = GtkBox::new(Orientation::Horizontal, 0);
        for (label, tip, action) in [
            ("Copy Here", "Copy these files into the folder shown", "shelf-copy"),
            ("Move Here", "Move these files into the folder shown", "shelf-move"),
            ("Clear", "Take everything off the shelf; the files stay where they are", "shelf-clear"),
        ] {
            let b = Button::builder().label(label).tooltip_text(ctx.keys.tooltip(tip, action)).focus_on_click(false).build();
            b.set_action_name(Some(&format!("win.{action}")));
            b.add_css_class("thunder-action");
            buttons.append(&b);
        }
        widget.append(&title);
        widget.append(&scroll);
        widget.append(&buttons);
        let shelf = Rc::new(Self { widget, ctx: ctx.clone(), title, items, buttons, on_show: Box::new(on_show) });

        // It appears as soon as there is something that could be put on it.
        let motion = DropControllerMotion::new();
        motion.connect_contains_pointer_notify({
            let weak = Rc::downgrade(&shelf);
            move |m| {
                if let Some(s) = weak.upgrade() {
                    s.widget.set_visible(!s.ctx.shelf().is_empty() || (m.contains_pointer() && is_files(m.drop())));
                }
            }
        });
        window.add_controller(motion);

        let target = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        target.connect_enter(|t, _, _| {
            if let Some(w) = t.widget() {
                w.add_css_class("thunder-drop");
            }
            gdk::DragAction::COPY
        });
        target.connect_leave(|t| {
            if let Some(w) = t.widget() {
                w.remove_css_class("thunder-drop");
            }
        });
        let c = ctx.clone();
        target.connect_drop(move |t, value, _, _| {
            t.emit_by_name::<()>("leave", &[]);
            let Ok(files) = value.get::<gdk::FileList>() else { return false };
            // The strip is rebuilt, which must not happen while its own event is handled.
            let (c, files) = (c.clone(), paths_of(&files));
            glib::idle_add_local_once(move || c.add_to_shelf(files));
            true
        });
        shelf.widget.add_controller(target);
        shelf.title.add_controller(drag_out(ctx, |c| c.shelf()));
        shelf.update();
        shelf
    }

    /// Shows what is on the shelf now.
    pub fn update(self: &Rc<Self>) {
        while let Some(c) = self.items.first_child() {
            self.items.remove(&c);
        }
        let list = self.ctx.shelf();
        self.widget.set_visible(!list.is_empty());
        self.buttons.set_visible(!list.is_empty());
        if list.is_empty() {
            self.title.set_text("Drop files here to keep them at hand");
            self.title.set_tooltip_text(None);
            return;
        }
        self.title.set_text(&format!("Shelf: {}", count_items(list.len())));
        self.title.set_tooltip_text(Some("Drag from here to take everything along"));
        for path in list.iter().take(SHOWN) {
            self.items.append(&self.chip(path.clone()));
        }
        if list.len() > SHOWN {
            self.items.append(&Label::new(Some(&format!("and {} more", list.len() - SHOWN))));
        }
    }

    fn chip(self: &Rc<Self>, path: PathBuf) -> GtkBox {
        let chip = GtkBox::new(Orientation::Horizontal, 5);
        chip.add_css_class("thunder-shelf-item");
        chip.set_tooltip_text(Some(&path.to_string_lossy()));
        let image = Image::builder().pixel_size(20).build();
        let name = Label::builder()
            .label(display_name(&path))
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .max_width_chars(20)
            .build();
        let remove = Button::builder().icon_name("window-close-symbolic").has_frame(false).valign(Align::Center).build();
        remove.set_focus_on_click(false);
        remove.set_tooltip_text(Some("Take off the shelf"));
        chip.append(&image);
        chip.append(&name);
        chip.append(&remove);

        let (ctx, p) = (self.ctx.clone(), path.clone());
        remove.connect_clicked(move |_| {
            let (ctx, p) = (ctx.clone(), p.clone());
            glib::idle_add_local_once(move || ctx.edit_shelf(|list| list.retain(|x| *x != p)));
        });
        let click = gtk4::GestureClick::new();
        let (weak, p) = (Rc::downgrade(self), path.clone());
        click.connect_released(move |_, _, _, _| {
            if let Some(s) = weak.upgrade() {
                (s.on_show)(p.clone());
            }
        });
        name.add_controller(click);
        let p = path.clone();
        chip.add_controller(drag_out(&self.ctx, move |_| vec![p.clone()]));

        // Whether it is a folder has to be read from the disk, which may be a slow one.
        let ctx = self.ctx.clone();
        glib::spawn_future_local(glib::clone!(
            #[weak]
            image,
            #[weak]
            chip,
            async move {
                match ctx.blocking(move || crate::fs::scanner::read_entry(&path)).await.flatten() {
                    Some(e) => ctx.set_icon(&image, &e, 20),
                    None => {
                        image.set_icon_name(Some("dialog-warning-symbolic"));
                        chip.set_tooltip_text(Some("This is not there any more"));
                    }
                }
            }
        ));
        chip
    }
}

fn drag_out(ctx: &AppContext, files: impl Fn(&AppContext) -> Vec<PathBuf> + 'static) -> DragSource {
    let drag = DragSource::new();
    drag.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE | gdk::DragAction::LINK);
    let ctx = ctx.clone();
    drag.connect_prepare(move |d, x, y| {
        let files = files(&ctx);
        let widget = d.widget().filter(|_| !files.is_empty())?;
        let picture = gtk4::WidgetPaintable::new(Some(&widget)).current_image();
        d.set_icon(Some(&picture), x as i32, y as i32);
        Some(files_provider(&files))
    });
    drag
}
