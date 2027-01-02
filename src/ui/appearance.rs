// src/ui/appearance.rs — The popover for themes, colors, icons and density
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, DropDown, Label, Orientation, Popover, Scale, Switch};

use crate::config::folder_colors::FOLDER_SWATCHES;
use crate::ui::context::AppContext;
use crate::ui::make_swatch_button;
use crate::ui::theme::{folder_rgb, themes, ACCENTS};

fn section(root: &GtkBox, text: &str) {
    root.append(&Label::builder().label(text).xalign(0.0).css_classes(["thunder-popover-section"]).build());
}

fn slider(root: &GtkBox, label: &str, (min, max, step): (f64, f64, f64), value: f64, on_change: impl Fn(f64) + 'static) {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.append(&Label::builder().label(label).xalign(0.0).width_chars(12).build());
    let scale = Scale::with_range(Orientation::Horizontal, min, max, step);
    scale.set_hexpand(true);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk4::PositionType::Right);
    scale.set_value(value);
    scale.connect_value_changed(move |s| on_change(s.value()));
    row.append(&scale);
    root.append(&row);
}

fn switch(root: &GtkBox, label: &str) -> Switch {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.append(&Label::builder().label(label).xalign(0.0).hexpand(true).build());
    let s = Switch::builder().valign(gtk4::Align::Center).build();
    row.append(&s);
    root.append(&row);
    s
}

/// A row of colors, one of which is chosen.
fn swatches(root: &GtkBox, ctx: &AppContext, list: Vec<(&'static str, &'static str, [u8; 3])>, active: &str, on_pick: impl Fn(&'static str) + 'static) {
    let row = GtkBox::new(Orientation::Horizontal, 4);
    let on_pick = Rc::new(on_pick);
    let buttons: Rc<Vec<(&'static str, [u8; 3], Button)>> = Rc::new(
        list.into_iter()
            .map(|(id, label, rgb)| (id, rgb, make_swatch_button(label, rgb, id.eq_ignore_ascii_case(active), &ctx.icons)))
            .collect(),
    );
    for (i, (id, _, b)) in buttons.iter().enumerate() {
        let (id, ctx, on_pick) = (*id, ctx.clone(), on_pick.clone());
        // Weak, as each button would otherwise keep the whole row alive.
        let all: Vec<_> = buttons.iter().map(|(_, rgb, b)| (*rgb, b.downgrade())).collect();
        b.connect_clicked(move |_| {
            on_pick(id);
            for (j, (rgb, b)) in all.iter().enumerate() {
                if let Some(image) = b.upgrade().and_then(|b| b.child()).and_downcast::<gtk4::Image>() {
                    image.set_paintable(Some(&ctx.icons.dot(*rgb, i == j, 36)));
                }
            }
        });
        row.append(b);
    }
    root.append(&row);
}

/// Builds the popover with the current settings. Made anew each time it is opened.
pub fn popover(ctx: &AppContext) -> Popover {
    let theme = ctx.look.theme();
    let root = GtkBox::new(Orientation::Vertical, 8);
    root.set_margin_start(6);
    root.set_margin_end(6);
    root.set_margin_top(4);
    root.set_margin_bottom(4);
    root.set_width_request(320);

    section(&root, "Theme");
    let (ids, names): (Vec<&str>, Vec<&str>) = themes().unzip();
    let list = DropDown::from_strings(&names);
    let current = ids.iter().position(|id| id.eq_ignore_ascii_case(&theme.preset)).unwrap_or(0);
    list.set_selected(current as u32);
    let c = ctx.clone();
    list.connect_selected_notify(move |d| {
        if let Some(id) = ids.get(d.selected() as usize) {
            c.change_look(|t| t.preset = id.to_string());
        }
    });
    root.append(&list);

    section(&root, "Selection");
    let c = ctx.clone();
    let accents = ACCENTS.iter().map(|(id, label, rgb)| (*id, *label, *rgb)).collect();
    swatches(&root, ctx, accents, &theme.accent, move |id| c.change_look(|t| t.accent = id.to_string()));

    section(&root, "Folders");
    let c = ctx.clone();
    let folders = std::iter::once(("system", "From the theme", folder_rgb(&theme.preset)))
        .chain(FOLDER_SWATCHES.iter().map(|s| (s.id, s.label, s.rgb)))
        .collect();
    let folder = ctx.default_folder_color.borrow().clone();
    swatches(&root, ctx, folders, &folder, move |id| c.set_default_folder_color(id));

    let own = switch(&root, "Thunder's own icons");
    own.set_active(ctx.own_icons());
    let c = ctx.clone();
    own.connect_active_notify(move |s| c.set_own_icons(s.is_active()));

    section(&root, "Shape and size");
    let c = ctx.clone();
    slider(&root, "Opacity %", (45.0, 100.0, 1.0), (theme.opacity * 100.0).round(), move |v| {
        c.change_look(|t| t.opacity = v / 100.0);
    });
    let c = ctx.clone();
    slider(&root, "Corners", (0.0, 14.0, 1.0), theme.corner_radius as f64, move |v| {
        c.change_look(|t| t.corner_radius = v as u32);
    });
    let c = ctx.clone();
    slider(&root, "Text size", (11.0, 16.0, 1.0), theme.font_size as f64, move |v| {
        c.change_look(|t| t.font_size = v as u32);
    });

    let zebra = switch(&root, "Alternating rows");
    zebra.set_active(theme.alternating_rows);
    let c = ctx.clone();
    zebra.connect_active_notify(move |s| c.change_look(|t| t.alternating_rows = s.is_active()));
    let compact = switch(&root, "Compact rows");
    compact.set_active(theme.compact_rows);
    let c = ctx.clone();
    compact.connect_active_notify(move |s| c.change_look(|t| t.compact_rows = s.is_active()));
    // These two follow the window's own commands.
    switch(&root, "Hidden files").set_action_name(Some("win.show-hidden"));
    switch(&root, "Vim keys").set_action_name(Some("win.vim-mode"));

    Popover::builder().child(&root).build()
}
