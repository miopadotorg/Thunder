// src/ui/appearance.rs — The popover for transparency, themes, colors and density
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, DropDown, Label, Orientation, Popover, Scale, Switch};

use crate::config::folder_colors::FOLDER_SWATCHES;
use crate::ui::context::AppContext;
use crate::ui::{make_swatch_button, ACCENT_SWATCHES};

/// Built-in themes as `(id, label)`.
pub const THEMES: &[(&str, &str)] = &[
    ("tahoe", "Tahoe Glass"),
    ("obsidian", "Obsidian"),
    ("midnight", "Midnight"),
    ("aurora", "Aurora"),
    ("rose", "Rose Quartz"),
    ("native", "Native (system theme)"),
];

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
            .map(|(id, label, rgb)| (id, rgb, make_swatch_button(id, label, rgb, id.eq_ignore_ascii_case(active), &ctx.icon_cache)))
            .collect(),
    );
    for (i, (id, _, b)) in buttons.iter().enumerate() {
        let (id, ctx, on_pick) = (*id, ctx.clone(), on_pick.clone());
        // Weak, as each button would otherwise keep the whole row alive.
        let all: Vec<_> = buttons.iter().map(|(id, rgb, b)| (*id, *rgb, b.downgrade())).collect();
        b.connect_clicked(move |_| {
            on_pick(id);
            for (j, (id, rgb, b)) in all.iter().enumerate() {
                if let Some(image) = b.upgrade().and_then(|b| b.child()).and_downcast::<gtk4::Image>() {
                    image.set_paintable(Some(&ctx.icon_cache.get_or_render_dot(id, *rgb, 22, i == j)));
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

    section(&root, "THEME");
    let names: Vec<&str> = THEMES.iter().map(|t| t.1).collect();
    let themes = DropDown::from_strings(&names);
    let current = THEMES.iter().position(|t| t.0.eq_ignore_ascii_case(&theme.preset)).unwrap_or(0);
    themes.set_selected(current as u32);
    let c = ctx.clone();
    themes.connect_selected_notify(move |d| {
        if let Some((id, _)) = THEMES.get(d.selected() as usize) {
            c.change_look(|t| t.preset = id.to_string());
        }
    });
    root.append(&themes);

    section(&root, "ACCENT COLOR");
    let c = ctx.clone();
    let accents = ACCENT_SWATCHES.iter().map(|(id, label, _, rgb)| (*id, *label, *rgb)).collect();
    swatches(&root, ctx, accents, &theme.accent, move |id| c.change_look(|t| t.accent = id.to_string()));

    section(&root, "FOLDER COLOR");
    let c = ctx.clone();
    let folders = std::iter::once(("system", "Icon theme", [100, 116, 139]))
        .chain(FOLDER_SWATCHES.iter().map(|s| (s.id, s.label, s.tab_rgb)))
        .collect();
    let folder = ctx.default_folder_color.borrow().clone();
    swatches(&root, ctx, folders, &folder, move |id| c.set_default_folder_color(id));

    section(&root, "SHAPE AND SIZE");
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
