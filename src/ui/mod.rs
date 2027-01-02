// src/ui/mod.rs — Native GTK4 UI layer (strictly virtualized models, zero blocking I/O)
pub mod appearance;
pub mod cells;
pub mod clipboard;
pub mod commands;
pub mod context;
pub mod devices;
pub mod dialogs;
pub mod dnd;
pub mod action_bar;
pub mod file_object;
pub mod icons;
pub mod inspector;
pub mod jobs;
pub mod keys;
pub mod location;
pub mod menu;
pub mod open;
pub mod pane;
pub mod pathbar;
pub mod sidebar;
pub mod shelf;
pub mod terminal_drawer;
pub mod theme;
pub mod thumbs;
pub mod tree;
pub mod window;

pub use theme::{build_theme_css, ThemeOptions};

/// A button for choosing a color.
pub fn make_swatch_button(label: &str, rgb: theme::Rgb, active: bool, icons: &icons::Icons) -> gtk4::Button {
    use gtk4::prelude::*;
    let image = gtk4::Image::builder().pixel_size(18).paintable(&icons.dot(rgb, active, 36)).build();
    let b = gtk4::Button::builder().child(&image).has_frame(false).focus_on_click(false).tooltip_text(label).build();
    b.add_css_class("thunder-swatch-btn");
    b
}
