// src/ui/dialogs/rename.rs — Renaming many files at once, with a preview
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{
    gio, glib, Button, CheckButton, ColumnView, ColumnViewColumn, DropDown, Entry, Grid, Label, ListItem, NoSelection,
    ScrolledWindow, SignalListItemFactory, SpinButton, Window,
};

use super::{button_row, dialog_window, label_dim, label_left, Style};
use crate::fs::ops::{count_items, FileOpKind};
use crate::fs::renamer::{preview_renames, ready_pairs, CaseTransform, RenamePreview, RenameRule, RenameStatus};
use crate::fs::FileEntry;
use crate::ui::context::AppContext;

const CASES: [(&str, CaseTransform); 6] = [
    ("Keep", CaseTransform::Keep),
    ("lower case", CaseTransform::Lower),
    ("UPPER CASE", CaseTransform::Upper),
    ("Title Case", CaseTransform::Title),
    ("snake_case", CaseTransform::Snake),
    ("kebab-case", CaseTransform::Kebab),
];

struct Renamer {
    ctx: AppContext,
    win: Window,
    entries: Vec<FileEntry>,
    find: Entry,
    replace: Entry,
    regex: CheckButton,
    ignore_case: CheckButton,
    template: Entry,
    start: SpinButton,
    step: SpinButton,
    digits: SpinButton,
    case: DropDown,
    status: Label,
    apply: Button,
    store: gio::ListStore,
    previews: RefCell<Vec<RenamePreview>>,
    /// Counts the changes of the rules; only the preview for the latest one is shown.
    generation: Cell<u64>,
}

impl Renamer {
    fn rule(&self) -> RenameRule {
        RenameRule {
            find_pattern: self.find.text().to_string(),
            replace_with: self.replace.text().to_string(),
            use_regex: self.regex.is_active(),
            case_insensitive: self.ignore_case.is_active(),
            replace_all: true,
            template: self.template.text().to_string(),
            num_start: self.start.value() as i64,
            num_step: self.step.value() as i64,
            num_pad: self.digits.value() as usize,
            case_transform: CASES.get(self.case.selected() as usize).map_or(CaseTransform::Keep, |c| c.1),
        }
    }

    fn changed(self: &Rc<Self>) {
        self.generation.set(self.generation.get() + 1);
        self.apply.set_sensitive(false);
        let (this, generation) = (self.clone(), self.generation.get());
        glib::spawn_future_local(async move {
            // Wait for a short pause in typing.
            glib::timeout_future(Duration::from_millis(120)).await;
            if this.generation.get() != generation {
                return;
            }
            let (entries, rule) = (this.entries.clone(), this.rule());
            let result = this.ctx.blocking(move || preview_renames(&entries, &rule)).await;
            if this.generation.get() != generation {
                return;
            }
            match result {
                Some(Ok(p)) => this.show(p),
                Some(Err(e)) => this.status.set_text(&e.to_string()),
                None => {}
            }
        });
    }

    fn show(&self, previews: Vec<RenamePreview>) {
        let count = |s: RenameStatus| previews.iter().filter(|p| p.status == s).count();
        let (ready, clashes, invalid) =
            (count(RenameStatus::Ready), count(RenameStatus::Collision), count(RenameStatus::Invalid));
        let mut text = match ready {
            0 => "Nothing to rename yet".to_string(),
            n => format!("{} will be renamed", count_items(n)),
        };
        if clashes > 0 {
            text += &format!(", {clashes} would have a name that is already taken");
        }
        if invalid > 0 {
            text += &format!(", {invalid} would have a name that cannot be used");
        }
        self.status.set_text(&text);
        self.apply.set_sensitive(ready > 0 && clashes + invalid == 0);
        let rows: Vec<_> = previews.iter().cloned().map(glib::BoxedAnyObject::new).collect();
        self.store.splice(0, self.store.n_items(), &rows);
        self.previews.replace(previews);
    }

    fn apply(&self) {
        match ready_pairs(&self.previews.borrow()) {
            Ok(pairs) => {
                self.ctx.submit(FileOpKind::BulkRename { pairs });
                self.win.close();
            }
            Err(e) => self.status.set_text(&e.to_string()),
        }
    }
}

fn column(title: &str, text: fn(&RenamePreview) -> &str) -> ColumnViewColumn {
    let factory = SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let label = Label::builder().xalign(0.0).ellipsize(gtk4::pango::EllipsizeMode::Middle).build();
        if let Some(item) = item.downcast_ref::<ListItem>() {
            item.set_child(Some(&label));
        }
    });
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else { return };
        let (Some(row), Some(label)) =
            (item.item().and_downcast::<glib::BoxedAnyObject>(), item.child().and_downcast::<Label>())
        else {
            return;
        };
        let p = row.borrow::<RenamePreview>();
        label.set_text(text(&p));
        label.set_tooltip_text(Some(text(&p)));
        for (class, on) in [
            ("error", matches!(p.status, RenameStatus::Collision | RenameStatus::Invalid)),
            ("dim-label", p.status == RenameStatus::Unchanged),
        ] {
            if on {
                label.add_css_class(class);
            } else {
                label.remove_css_class(class);
            }
        }
    });
    ColumnViewColumn::new(Some(title), Some(factory))
}

pub fn open_bulk_renamer(ctx: &AppContext, parent: Option<&Window>, entries: Vec<FileEntry>) {
    let (win, root) = dialog_window(parent, &format!("Rename {}", count_items(entries.len())), 860);
    win.set_modal(false);
    win.set_default_height(580);

    let grid = Grid::builder().row_spacing(8).column_spacing(10).build();
    let entry = |hint: &str| Entry::builder().hexpand(true).placeholder_text(hint).build();
    let spin = |from: f64, to: f64, value: f64| {
        let s = SpinButton::with_range(from, to, 1.0);
        s.set_value(value);
        s
    };
    let cases: Vec<&str> = CASES.iter().map(|c| c.0).collect();
    let r = Rc::new(Renamer {
        ctx: ctx.clone(),
        win: win.clone(),
        entries,
        find: entry("Text to replace"),
        replace: entry("New text"),
        regex: CheckButton::with_label("Regular expression"),
        ignore_case: CheckButton::with_label("Ignore case"),
        template: entry("{name}_{num}.{ext}"),
        start: spin(0.0, 999_999.0, 1.0),
        step: spin(1.0, 1000.0, 1.0),
        digits: spin(1.0, 8.0, 3.0),
        case: DropDown::from_strings(&cases),
        status: label_dim(""),
        apply: Button::with_label("Rename"),
        store: gio::ListStore::new::<glib::BoxedAnyObject>(),
        previews: RefCell::default(),
        generation: Cell::new(0),
    });
    r.regex.set_tooltip_text(Some("Use groups in the new text as $1, $2 …"));
    r.template.set_tooltip_text(Some(
        "Builds the whole name from parts:\n{name}  name without extension\n{ext}  extension\n{num}  number\n\
         {exif.date}  day a photo was taken\n{img.width}  {img.height}  size of an image",
    ));

    let place = |w: &gtk4::Widget, col: i32, row: i32, width: i32| grid.attach(w, col, row, width, 1);
    place(label_left("Find").upcast_ref(), 0, 0, 1);
    place(r.find.upcast_ref(), 1, 0, 5);
    place(r.regex.upcast_ref(), 6, 0, 1);
    place(label_left("Replace with").upcast_ref(), 0, 1, 1);
    place(r.replace.upcast_ref(), 1, 1, 5);
    place(r.ignore_case.upcast_ref(), 6, 1, 1);
    place(label_left("Template").upcast_ref(), 0, 2, 1);
    place(r.template.upcast_ref(), 1, 2, 5);
    place(r.case.upcast_ref(), 6, 2, 1);
    place(label_left("Numbers from").upcast_ref(), 0, 3, 1);
    place(r.start.upcast_ref(), 1, 3, 1);
    place(label_left("in steps of").upcast_ref(), 2, 3, 1);
    place(r.step.upcast_ref(), 3, 3, 1);
    place(label_left("digits").upcast_ref(), 4, 3, 1);
    place(r.digits.upcast_ref(), 5, 3, 1);
    root.append(&grid);

    let view = ColumnView::new(Some(NoSelection::new(Some(r.store.clone()))));
    for (title, text, expand) in [
        ("Name now", (|p| p.original_name.as_str()) as fn(&RenamePreview) -> &str, true),
        ("New name", |p| p.new_name.as_str(), true),
        ("", |p| if p.status == RenameStatus::Unchanged { "" } else { p.status.label() }, false),
    ] {
        let c = column(title, text);
        c.set_expand(expand);
        view.append_column(&c);
    }
    root.append(&ScrolledWindow::builder().vexpand(true).child(&view).build());
    r.status.set_wrap(true);
    root.append(&r.status);

    let row = button_row();
    let cancel = Button::with_label("Cancel");
    cancel.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    Style::Suggested.apply(&r.apply);
    row.append(&cancel);
    row.append(&r.apply);
    root.append(&row);

    // The window owns the state; the widgets only point to it.
    let weak = Rc::downgrade(&r);
    let changed = move || {
        if let Some(r) = weak.upgrade() {
            r.changed();
        }
    };
    for e in [&r.find, &r.replace, &r.template] {
        let c = changed.clone();
        e.connect_changed(move |_| c());
        let weak = Rc::downgrade(&r);
        e.connect_activate(move |_| {
            if let Some(r) = weak.upgrade().filter(|r| r.apply.is_sensitive()) {
                r.apply();
            }
        });
    }
    for b in [&r.regex, &r.ignore_case] {
        let c = changed.clone();
        b.connect_toggled(move |_| c());
    }
    for s in [&r.start, &r.step, &r.digits] {
        let c = changed.clone();
        s.connect_value_changed(move |_| c());
    }
    r.case.connect_selected_notify(move |_| changed());
    let weak = Rc::downgrade(&r);
    r.apply.connect_clicked(move |_| {
        if let Some(r) = weak.upgrade() {
            r.apply();
        }
    });
    r.changed();
    let find = r.find.clone();
    let owner = RefCell::new(Some(r));
    win.connect_destroy(move |_| {
        owner.take();
    });
    win.present();
    find.grab_focus();
}
