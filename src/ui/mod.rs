// src/ui/mod.rs — Native GTK4 UI layer (strictly virtualized models, zero blocking I/O)
pub mod appearance;
pub mod cells;
pub mod clipboard;
pub mod commands;
pub mod context;
pub mod devices;
pub mod dialogs;
pub mod dnd;
pub mod file_object;
pub mod inspector;
pub mod jobs;
pub mod keys;
pub mod location;
pub mod menu;
pub mod open;
pub mod pane;
pub mod pathbar;
pub mod sidebar;
pub mod terminal_drawer;
pub mod thumbs;
pub mod tree;
pub mod window;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;

use crate::config::folder_colors::{render_dot_rgba, render_folder_icon_rgba, FolderSwatch};

/// Live aesthetic options driving `build_theme_css`.
#[derive(Debug, Clone)]
pub struct ThemeOptions {
    pub opacity: f64,
    pub preset: String,
    pub accent: String,
    pub corner_radius: u32,
    pub font_size: u32,
    pub compact_rows: bool,
    pub alternating_rows: bool,
}

impl Default for ThemeOptions {
    fn default() -> Self {
        Self {
            opacity: 0.86,
            preset: "tahoe".into(),
            accent: "default".into(),
            corner_radius: 8,
            font_size: 13,
            compact_rows: false,
            alternating_rows: true,
        }
    }
}

/// Curated UI accent color overrides `(id, label, hex, rgb)`.
pub const ACCENT_SWATCHES: &[(&str, &str, &str, [u8; 3])] = &[
    ("default", "Auto", "#64748b", [100, 116, 139]),
    ("blue", "Blue", "#38bdf8", [56, 189, 248]),
    ("cyan", "Cyan", "#22d3ee", [34, 211, 238]),
    ("purple", "Purple", "#a78bfa", [167, 139, 250]),
    ("pink", "Pink", "#f472b6", [244, 114, 182]),
    ("orange", "Orange", "#fb923c", [251, 146, 60]),
    ("green", "Green", "#34d399", [52, 211, 153]),
    ("gold", "Gold", "#facc15", [250, 204, 21]),
];

pub fn accent_hex(id: &str) -> Option<&'static str> {
    if id.eq_ignore_ascii_case("default") || id.is_empty() {
        return None;
    }
    ACCENT_SWATCHES
        .iter()
        .find(|(k, _, _, _)| k.eq_ignore_ascii_case(id))
        .map(|(_, _, hex, _)| *hex)
}

/// Cached GPU-friendly `gdk::MemoryTexture` instances for colored folder icons & dots.
#[derive(Clone, Default)]
pub struct FolderIconCache {
    textures: Rc<RefCell<HashMap<(String, u32), gdk::MemoryTexture>>>,
    dots: Rc<RefCell<HashMap<(String, u32, bool), gdk::MemoryTexture>>>,
}

impl FolderIconCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_render(&self, swatch: &FolderSwatch, size: u32) -> gdk::MemoryTexture {
        let key = (swatch.id.to_string(), size);
        if let Some(tex) = self.textures.borrow().get(&key) {
            return tex.clone();
        }
        let rgba = render_folder_icon_rgba(swatch, size);
        let bytes = glib::Bytes::from_owned(rgba);
        let tex = gdk::MemoryTexture::new(
            size as i32,
            size as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            (size * 4) as usize,
        );
        self.textures.borrow_mut().insert(key, tex.clone());
        tex
    }

    pub fn get_or_render_dot(
        &self,
        id: &str,
        rgb: [u8; 3],
        size: u32,
        ring: bool,
    ) -> gdk::MemoryTexture {
        let key = (id.to_string(), size, ring);
        if let Some(tex) = self.dots.borrow().get(&key) {
            return tex.clone();
        }
        let rgba = render_dot_rgba(rgb, size, ring);
        let bytes = glib::Bytes::from_owned(rgba);
        let tex = gdk::MemoryTexture::new(
            size as i32,
            size as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            (size * 4) as usize,
        );
        self.dots.borrow_mut().insert(key, tex.clone());
        tex
    }
}

/// Builds a circular swatch button containing a rendered RGBA circle `Image`
/// so color swatches remain vivid regardless of the user's GTK theme CSS.
pub fn make_swatch_button(
    id: &str,
    label: &str,
    rgb: [u8; 3],
    active: bool,
    cache: &FolderIconCache,
) -> gtk4::Button {
    use gtk4::prelude::*;
    let b = gtk4::Button::new();
    b.set_has_frame(false);
    b.set_focus_on_click(false);
    b.set_cursor_from_name(Some("pointer"));
    b.add_css_class("thunder-swatch-btn");
    b.set_tooltip_text(Some(label));

    let img = gtk4::Image::new();
    img.set_pixel_size(18);
    let tex = cache.get_or_render_dot(id, rgb, 22, active);
    img.set_paintable(Some(&tex));
    b.set_child(Some(&img));
    b
}

/// Builds dynamic frosted-glass GTK4 CSS for live transparency, 6 themes, accent overrides,
/// corner radius, font size, compact density, alternating row bands, and color swatches.
pub fn build_theme_css(opts: &ThemeOptions) -> String {
    let a = opts.opacity.clamp(0.45, 1.0);
    let side_a = (a * 0.88).clamp(0.38, 0.98);
    let bar_a = (a * 0.94).clamp(0.44, 0.99);
    let row_pad_v = if opts.compact_rows { 2 } else { 5 };
    let grid_pad = if opts.compact_rows { 6 } else { 10 };
    let radius = opts.corner_radius.clamp(0, 14);
    let pill_radius = radius.saturating_add(1).min(16);
    let font_px = opts.font_size.clamp(11, 16);

    let (win_bg, side_bg, header_bg, status_bg, border_css, pill_bg, default_accent, fg_css, is_native) =
        match opts.preset.to_ascii_lowercase().as_str() {
            "obsidian" => (
                format!("rgba(11, 13, 18, {a:.3})"),
                format!("rgba(7, 9, 13, {side_a:.3})"),
                format!("rgba(9, 11, 15, {bar_a:.3})"),
                format!("rgba(8, 10, 14, {bar_a:.3})"),
                "rgba(255, 255, 255, 0.07)".to_string(),
                "rgba(255, 255, 255, 0.06)".to_string(),
                "#38bdf8",
                "color: #edf2f7;",
                false,
            ),
            "midnight" => (
                format!("rgba(22, 26, 44, {a:.3})"),
                format!("rgba(16, 20, 35, {side_a:.3})"),
                format!("rgba(19, 23, 40, {bar_a:.3})"),
                format!("rgba(16, 19, 34, {bar_a:.3})"),
                "rgba(190, 205, 255, 0.11)".to_string(),
                "rgba(160, 180, 255, 0.08)".to_string(),
                "#818cf8",
                "color: #eef2ff;",
                false,
            ),
            "aurora" => (
                format!("rgba(14, 29, 34, {a:.3})"),
                format!("rgba(10, 22, 27, {side_a:.3})"),
                format!("rgba(12, 26, 31, {bar_a:.3})"),
                format!("rgba(10, 22, 27, {bar_a:.3})"),
                "rgba(120, 240, 215, 0.12)".to_string(),
                "rgba(80, 220, 195, 0.08)".to_string(),
                "#2dd4bf",
                "color: #ecfdf5;",
                false,
            ),
            "rose" => (
                format!("rgba(34, 20, 30, {a:.3})"),
                format!("rgba(26, 14, 23, {side_a:.3})"),
                format!("rgba(30, 17, 27, {bar_a:.3})"),
                format!("rgba(26, 14, 23, {bar_a:.3})"),
                "rgba(255, 190, 215, 0.12)".to_string(),
                "rgba(255, 160, 200, 0.08)".to_string(),
                "#f472b6",
                "color: #fdf2f8;",
                false,
            ),
            "native" => (
                format!("alpha(@theme_bg_color, {a:.3})"),
                format!("alpha(@theme_base_color, {side_a:.3})"),
                format!("alpha(@theme_bg_color, {bar_a:.3})"),
                format!("alpha(@theme_bg_color, {bar_a:.3})"),
                "alpha(@borders, 0.55)".to_string(),
                "alpha(@theme_fg_color, 0.06)".to_string(),
                "@theme_selected_bg_color",
                "",
                true,
            ),
            _ => (
                // "tahoe" — macOS Tahoe frosted dark glass
                format!("rgba(24, 26, 35, {a:.3})"),
                format!("rgba(18, 20, 28, {side_a:.3})"),
                format!("rgba(21, 23, 32, {bar_a:.3})"),
                format!("rgba(18, 20, 28, {bar_a:.3})"),
                "rgba(255, 255, 255, 0.09)".to_string(),
                "rgba(255, 255, 255, 0.065)".to_string(),
                "#0a84ff",
                "color: #f2f4f8;",
                false,
            ),
        };

    let accent = accent_hex(&opts.accent).unwrap_or(default_accent);
    // Menus and dialogs are not see-through, as text on top of other text is hard to read.
    let solid = match win_bg.strip_prefix("rgba(").and_then(|c| c.rsplit_once(',')) {
        Some((rgb, _)) => format!("rgb({rgb})"),
        None => "@theme_bg_color".to_string(),
    };
    let active_bg = if is_native && accent_hex(&opts.accent).is_none() {
        "alpha(@theme_selected_bg_color, 0.24)".to_string()
    } else {
        format!("alpha({accent}, 0.24)")
    };

    let zebra_css = if opts.alternating_rows {
        format!(
            ".thunder-pane columnview > listview > row:nth-child(even) {{ background-color: {pill_bg}; }}"
        )
    } else {
        String::new()
    };

    format!(
        r#"
window.thunder-window {{
    background-color: {win_bg};
    font-size: {font_px}px;
    border-radius: 12px;
    box-shadow: none;
    outline: none;
    {fg_css}
}}

window.thunder-window > headerbar,
headerbar.thunder-header {{
    background-color: {header_bg};
    background-image: none;
    border-bottom: 1px solid {border_css};
    border-top-left-radius: 12px;
    border-top-right-radius: 12px;
    box-shadow: none;
    min-height: 44px;
    padding: 0 8px;
}}

window.thunder-window headerbar button {{
    background-image: none;
    box-shadow: none;
    min-height: 28px;
    min-width: 28px;
    padding: 2px 6px;
    margin: 2px 1px;
    border-color: transparent;
    border-radius: {radius}px;
    background-color: transparent;
}}

window.thunder-window headerbar button:hover {{
    background-color: {pill_bg};
}}

window.thunder-window headerbar button:checked,
window.thunder-window button.toggle:checked {{
    background-color: {active_bg};
    background-image: none;
    border-color: alpha({accent}, 0.45);
}}

.thunder-sidebar .linked > button {{
    background-color: {pill_bg};
    background-image: none;
    border-color: {border_css};
    box-shadow: none;
    min-height: 26px;
}}

/* Keep internal list/grid layers transparent so compositor blur shines through */
.thunder-pane scrolledwindow,
.thunder-pane scrolledwindow > viewport,
.thunder-pane columnview,
.thunder-pane columnview > listview,
.thunder-pane gridview,
.thunder-sidebar scrolledwindow,
.thunder-sidebar scrolledwindow > viewport,
.thunder-inspector scrolledwindow,
.thunder-inspector scrolledwindow > viewport,
paned,
paned > separator {{
    background-color: transparent;
    background-image: none;
}}

window.thunder-window paned.horizontal > separator:dir(ltr),
window.thunder-window paned.horizontal > separator:dir(rtl),
window.thunder-window paned.vertical > separator,
window.thunder-window paned > separator {{
    background-color: {border_css};
    background-image: none;
    box-shadow: none;
    margin: 0;
    padding: 0;
    min-width: 1px;
    min-height: 1px;
}}

.thunder-sidebar {{
    background-color: {side_bg};
    border-right: 1px solid {border_css};
    padding: 8px 8px 10px 8px;
}}

.thunder-section-label {{
    font-size: 10px;
    font-weight: 800;
    letter-spacing: 0.06em;
    opacity: 0.52;
    margin-top: 10px;
    margin-bottom: 3px;
    padding-left: 8px;
}}

.thunder-sidebar-row {{
    padding: 2px 8px;
    min-height: 26px;
    margin: 0;
    border-radius: {radius}px;
    background-image: none;
    box-shadow: none;
    transition: background-color 120ms ease;
}}

.thunder-sidebar-row:hover {{
    background-color: {pill_bg};
}}

.thunder-sidebar-active {{
    background-color: {active_bg};
    box-shadow: inset 0 0 0 1px alpha({accent}, 0.45);
    font-weight: 600;
}}

.thunder-disk-box {{
    margin-top: 8px;
    margin-bottom: 2px;
    padding: 8px 10px;
    border-radius: {radius}px;
    background-color: {pill_bg};
    border: 1px solid {border_css};
}}

.thunder-disk-bar {{
    min-height: 6px;
    margin-top: 2px;
}}

.thunder-disk-bar trough {{
    min-height: 6px;
    border-radius: 99px;
    border: none;
    padding: 0;
    background-color: rgba(255, 255, 255, 0.12);
}}

.thunder-disk-bar progress {{
    min-height: 6px;
    border-radius: 99px;
    border: none;
    margin: 0;
    background-color: {accent};
}}

.thunder-pane {{
    background-color: transparent;
    padding: 0;
    border: 1px solid transparent;
    border-radius: 0;
}}

.thunder-pane-active {{
    border-color: alpha({accent}, 0.62);
}}

.thunder-pane columnview > listview > row {{
    padding: 0;
    margin: 0;
    min-height: 28px;
    border-radius: {radius}px;
    border: none;
    box-shadow: none;
    transition: background-color 100ms ease;
}}

.thunder-pane columnview > listview > row > cell {{
    padding: {row_pad_v}px 8px;
    margin: 0;
    min-height: 26px;
    border: none;
}}

{zebra_css}

.thunder-pane columnview > listview > row:hover {{
    background-color: {pill_bg};
}}

.thunder-pane columnview > listview > row:selected {{
    background-color: {active_bg};
    box-shadow: inset 0 0 0 1px alpha({accent}, 0.45);
}}

.thunder-pane columnview > header > button {{
    background-color: transparent;
    background-image: none;
    border: none;
    border-bottom: 1px solid {border_css};
    border-radius: 0;
    box-shadow: none;
    font-weight: 600;
    font-size: 11px;
    opacity: 0.85;
    padding: 5px 10px;
    margin: 0;
}}

.thunder-grid-card {{
    padding: {grid_pad}px;
    border-radius: {pill_radius}px;
    background-color: transparent;
    transition: background-color 120ms ease;
}}

.thunder-pane gridview > child {{
    margin: 4px;
    border-radius: {pill_radius}px;
}}

/* The default theme keeps a lot of space around boxes in grids. */
.thunder-pane gridview > child box {{
    margin: 0;
    border-spacing: 0;
}}

.thunder-pane gridview > child:hover {{
    background-color: {pill_bg};
}}

.thunder-pane gridview > child:selected {{
    background-color: {active_bg};
    box-shadow: inset 0 0 0 1px alpha({accent}, 0.45);
}}

.thunder-tabbar {{
    padding: 5px 8px;
    background-color: rgba(0, 0, 0, 0.14);
    border-bottom: 1px solid {border_css};
}}

.thunder-tab-pill {{
    padding: 1px 6px;
    border-radius: {radius}px;
    background-color: {pill_bg};
    border: 1px solid transparent;
}}

.thunder-tab-pill button {{
    min-height: 22px;
    padding: 0 4px;
    margin: 0;
    background: transparent;
    background-image: none;
    box-shadow: none;
    border: none;
}}

.thunder-tab-pill-active {{
    background-color: {active_bg};
    border-color: alpha({accent}, 0.42);
    font-weight: 600;
}}

.thunder-pathbar-pill {{
    background-color: {pill_bg};
    border: 1px solid {border_css};
    border-radius: {pill_radius}px;
    padding: 2px 6px;
    min-height: 30px;
}}

.thunder-breadcrumb-btn {{
    padding: 2px 8px;
    min-height: 24px;
    border-radius: {radius}px;
    background: transparent;
    background-image: none;
    box-shadow: none;
    border: none;
    font-weight: 500;
}}

.thunder-breadcrumb-btn:hover {{
    background-color: {active_bg};
}}

.thunder-filter-bar {{
    padding: 5px 8px;
    border-bottom: 1px solid {border_css};
    background-color: {pill_bg};
}}

.thunder-archive-banner {{
    padding: 5px 10px;
    background-color: {active_bg};
    border-bottom: 1px solid alpha({accent}, 0.35);
}}

.thunder-inspector {{
    background-color: {side_bg};
    border-left: 1px solid {border_css};
    padding: 12px;
}}

.thunder-inspector-preview {{
    border-radius: {pill_radius}px;
    background-color: {pill_bg};
    border: 1px solid {border_css};
    padding: 8px;
}}

.thunder-inspector-text {{
    font-family: monospace;
    font-size: 11px;
    background-color: rgba(0, 0, 0, 0.22);
    border-radius: {radius}px;
    padding: 6px;
}}

.thunder-statusbar {{
    padding: 4px 12px;
    font-size: 12px;
    border-top: 1px solid {border_css};
    background-color: {status_bg};
}}

.thunder-terminal-view {{
    font-family: monospace;
    background-color: rgba(14, 16, 22, 0.94);
    color: #e2e6ef;
    padding: 6px;
}}

.thunder-terminal-drawer {{
    border-top: 1px solid {border_css};
    background-color: {header_bg};
}}

.thunder-vim-badge {{
    padding: 2px 8px;
    border-radius: 99px;
    font-size: 11px;
    font-weight: 700;
    background-color: #2f855a;
    color: #ffffff;
}}

.thunder-popover-section {{
    font-size: 10px;
    font-weight: 800;
    letter-spacing: 0.05em;
    opacity: 0.55;
    margin-top: 4px;
}}

/* Menus and dialogs */
window.thunder-window popover > contents,
window.thunder-dialog popover > contents {{
    background-color: {solid};
    background-image: none;
    border: 1px solid {border_css};
    border-radius: {pill_radius}px;
    {fg_css}
}}

window.thunder-window popover > arrow,
window.thunder-dialog popover > arrow {{
    background-color: {solid};
    border: 1px solid {border_css};
}}

window.thunder-window popover modelbutton {{
    min-height: 26px;
}}

window.thunder-window popover separator {{
    margin: 3px 0;
}}

window.thunder-window popover modelbutton:hover,
window.thunder-window popover modelbutton:selected {{
    background-color: {active_bg};
}}

window.thunder-dialog {{
    background-color: {solid};
    font-size: {font_px}px;
    {fg_css}
}}

window.thunder-dialog entry,
window.thunder-dialog spinbutton,
window.thunder-dialog textview,
window.thunder-dialog list,
window.thunder-dialog listview,
window.thunder-dialog columnview,
window.thunder-window popover entry {{
    background-color: {pill_bg};
    background-image: none;
}}

window.thunder-dialog textview text,
window.thunder-dialog columnview listview {{
    background-color: transparent;
}}

window.thunder-dialog headerbar {{
    background-color: {solid};
    background-image: none;
    border-bottom: 1px solid {border_css};
    box-shadow: none;
}}

.thunder-toast {{
    background-color: {solid};
    border: 1px solid alpha({accent}, 0.55);
    border-radius: {pill_radius}px;
    padding: 6px 6px 6px 14px;
    box-shadow: 0 4px 14px rgba(0, 0, 0, 0.35);
    {fg_css}
}}

.thunder-busy > button {{
    color: {accent};
}}

.thunder-jobs {{
    padding: 6px;
}}

/* States of files and drop targets */
.thunder-drop {{
    background-color: {active_bg};
    box-shadow: inset 0 0 0 2px {accent};
}}

/* The default theme turns the text of buttons green. */
window.thunder-window button:drop(active),
.thunder-tab-pill:drop(active) {{
    color: inherit;
    border-color: {accent};
    box-shadow: inset 0 0 0 1px {accent};
}}

.thunder-files.thunder-drop {{
    background-color: alpha({accent}, 0.06);
}}

.thunder-files.thunder-drop-inside {{
    background: none;
    box-shadow: none;
}}

.thunder-drag {{
    background: none;
}}

.thunder-drag label {{
    background-color: {accent};
    color: #ffffff;
    border-radius: 99px;
    padding: 1px 7px;
    font-weight: bold;
}}

.thunder-cut {{
    opacity: 0.5;
}}

.thunder-hidden {{
    opacity: 0.7;
}}

.thunder-detail {{
    opacity: 0.68;
    font-size: 0.9em;
}}

.thunder-pane gridview.thunder-compact > child {{
    margin: 1px 2px;
    padding: 0;
}}

.thunder-compact-card {{
    padding: {row_pad_v}px 8px;
}}

window.thunder-window *:focus-visible,
window.thunder-dialog *:focus-visible {{
    outline-color: alpha({accent}, 0.6);
}}

.thunder-empty {{
    opacity: 0.62;
    padding: 24px;
}}

.thunder-path-row {{
    padding: 5px 8px;
    border-bottom: 1px solid {border_css};
}}

.thunder-breadcrumb-current {{
    font-weight: 700;
}}

.thunder-tree,
.thunder-tree > row {{
    background-color: transparent;
    background-image: none;
}}

.thunder-tree > row {{
    padding: 0;
    margin: 0;
    border-radius: {radius}px;
}}

.thunder-tree treeexpander {{
    min-height: 26px;
    border-spacing: 2px;
}}

.thunder-tree treeexpander indent,
.thunder-tree treeexpander expander {{
    min-width: 16px;
}}

.thunder-tree > row:hover {{
    background-color: {pill_bg};
}}

.thunder-tree > row:selected {{
    background-color: {active_bg};
    box-shadow: inset 0 0 0 1px alpha({accent}, 0.45);
}}

/* Circular color swatch buttons & folder tag dots */
popover button.thunder-swatch-btn,
button.thunder-swatch-btn {{
    min-width: 20px;
    min-height: 20px;
    padding: 1px;
    border-radius: 99px;
    border: none;
    background-color: transparent;
    background-image: none;
    box-shadow: none;
}}

popover button.thunder-swatch-btn:hover,
button.thunder-swatch-btn:hover {{
    background-color: rgba(255, 255, 255, 0.14);
}}

.swatch-blue   {{ background-color: #38bdf8; }}
.swatch-purple {{ background-color: #a78bfa; }}
.swatch-pink   {{ background-color: #f472b6; }}
.swatch-red    {{ background-color: #fb7185; }}
.swatch-orange {{ background-color: #fb923c; }}
.swatch-yellow {{ background-color: #facc15; }}
.swatch-green  {{ background-color: #34d399; }}
.swatch-teal   {{ background-color: #2dd4bf; }}
.swatch-cyan   {{ background-color: #22d3ee; }}
.swatch-gold   {{ background-color: #facc15; }}
.swatch-default {{ background-color: #64748b; }}
.swatch-reset  {{
    background-color: rgba(255, 255, 255, 0.14);
    font-size: 10px;
    font-weight: 700;
}}
"#
    )
}
