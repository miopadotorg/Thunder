// src/ui/theme.rs — The looks of the program: palettes, and the style sheet made from one
use crate::config::{DEFAULT_RADIUS, DEFAULT_THEME};

/// What the user can change about the look.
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
            opacity: 1.0,
            preset: DEFAULT_THEME.into(),
            accent: "default".into(),
            corner_radius: DEFAULT_RADIUS,
            font_size: 13,
            compact_rows: false,
            alternating_rows: false,
        }
    }
}

pub type Rgb = [u8; 3];

/// A built-in theme. The files lie on `ground`; everything around them is `chrome`.
pub struct Palette {
    pub id: &'static str,
    pub label: &'static str,
    pub dark: bool,
    pub chrome: Rgb,
    pub ground: Rgb,
    /// Menus and dialogs.
    pub raised: Rgb,
    pub line: Rgb,
    pub ink: Rgb,
    pub faint: Rgb,
    /// Fills what is selected. Used for little else, so that it keeps its meaning.
    pub mark: Rgb,
    /// Folders without a color of their own.
    pub folder: Rgb,
}

pub const PALETTES: &[Palette] = &[
    // The sky before a thunderstorm, and the yellow light below it.
    Palette {
        id: "storm",
        label: "Storm",
        dark: true,
        chrome: [0x25, 0x2c, 0x2b],
        ground: [0x2f, 0x37, 0x35],
        raised: [0x3a, 0x44, 0x41],
        line: [0x48, 0x53, 0x4f],
        ink: [0xec, 0xee, 0xe4],
        faint: [0xac, 0xb6, 0xac],
        mark: [0xf2, 0xc2, 0x30],
        folder: [0x8d, 0xb0, 0xa4],
    },
    Palette {
        id: "daylight",
        label: "Daylight",
        dark: false,
        chrome: [0xd3, 0xd9, 0xcf],
        ground: [0xf0, 0xf2, 0xeb],
        raised: [0xfb, 0xfc, 0xf8],
        line: [0xb4, 0xbd, 0xb1],
        ink: [0x1f, 0x28, 0x26],
        faint: [0x4e, 0x5b, 0x55],
        mark: [0xf5, 0xc8, 0x36],
        folder: [0x5f, 0x8f, 0x84],
    },
    // For those who learned to manage files in two blue panels.
    Palette {
        id: "commander",
        label: "Commander",
        dark: true,
        chrome: [0x14, 0x2c, 0x74],
        ground: [0x1b, 0x3c, 0x98],
        raised: [0x20, 0x43, 0xa2],
        line: [0x45, 0x67, 0xc2],
        ink: [0xe6, 0xf4, 0xf4],
        faint: [0xa6, 0xc6, 0xe6],
        mark: [0x3f, 0xcf, 0xcd],
        folder: [0xf0, 0xd9, 0x6a],
    },
];

/// The theme that takes its colors from the desktop.
pub const SYSTEM: &str = "system";

/// Built-in themes as `(id, label)`.
pub fn themes() -> impl Iterator<Item = (&'static str, &'static str)> {
    PALETTES.iter().map(|p| (p.id, p.label)).chain([(SYSTEM, "Desktop colors")])
}

/// Nothing for the system theme, and the default theme for a name that is not known.
pub fn palette(id: &str) -> Option<&'static Palette> {
    (!id.eq_ignore_ascii_case(SYSTEM)).then(|| PALETTES.iter().find(|p| p.id.eq_ignore_ascii_case(id)).unwrap_or(&PALETTES[0]))
}

/// Color of folders that have none of their own.
pub fn folder_rgb(theme: &str) -> Rgb {
    palette(theme).unwrap_or(&PALETTES[0]).folder
}

/// Colors for the selection as `(id, label, color)`. The first stands for the theme's own.
pub const ACCENTS: &[(&str, &str, Rgb)] = &[
    ("default", "From the theme", [0x8a, 0x94, 0x8e]),
    ("gold", "Yellow", [0xf2, 0xc2, 0x30]),
    ("orange", "Orange", [0xe8, 0x8b, 0x3a]),
    ("pink", "Coral", [0xe8, 0x7b, 0x6c]),
    ("purple", "Lilac", [0xb7, 0x9a, 0xd6]),
    ("blue", "Sky", [0x7c, 0xb0, 0xde]),
    ("cyan", "Lagoon", [0x4f, 0xc2, 0xc0]),
    ("green", "Moss", [0x9c, 0xbf, 0x5c]),
];

pub fn accent_rgb(id: &str) -> Option<Rgb> {
    ACCENTS.iter().skip(1).find(|a| a.0.eq_ignore_ascii_case(id)).map(|a| a.2)
}

fn css([r, g, b]: Rgb) -> String {
    format!("rgb({r}, {g}, {b})")
}

/// Black or white, whichever can be read better on a color.
pub fn ink_on([r, g, b]: Rgb) -> Rgb {
    let light = 299 * r as u32 + 587 * g as u32 + 114 * b as u32;
    if light > 140_000 { [0x20, 0x24, 0x1c] } else { [0xfb, 0xfb, 0xf5] }
}

pub fn build_theme_css(opts: &ThemeOptions) -> String {
    let opacity = opts.opacity.clamp(0.45, 1.0);
    let radius = opts.corner_radius.min(14);
    let window_radius = (radius + 2).min(12);
    let font = opts.font_size.clamp(11, 16);
    let (row_pad, grid_pad, side_height) = if opts.compact_rows { (1, 5, 22) } else { (4, 9, 27) };
    let own_mark = accent_rgb(&opts.accent);

    let named = |n: &str| format!("@{n}");
    let (chrome, ground, raised, line, ink, faint, mark, on_mark) = match palette(&opts.preset) {
        Some(p) => {
            let mark = own_mark.unwrap_or(p.mark);
            (css(p.chrome), css(p.ground), css(p.raised), css(p.line), css(p.ink), css(p.faint), css(mark), css(ink_on(mark)))
        }
        None => (
            named("theme_bg_color"),
            named("theme_base_color"),
            named("theme_bg_color"),
            "alpha(@borders, 0.8)".into(),
            named("theme_fg_color"),
            "alpha(@theme_fg_color, 0.7)".into(),
            own_mark.map_or_else(|| named("theme_selected_bg_color"), css),
            own_mark.map_or_else(|| named("theme_selected_fg_color"), |m| css(ink_on(m))),
        ),
    };
    // Only the window lets the desktop through. Text over other text is hard to read, so menus
    // and dialogs never do.
    let (chrome_bg, ground_bg) = (format!("alpha({chrome}, {opacity:.3})"), format!("alpha({ground}, {opacity:.3})"));
    let zebra = if opts.alternating_rows {
        format!(".thunder-pane columnview > listview > row:nth-child(even):not(:selected):not(:hover) {{ background-color: alpha({ink}, 0.035); }}")
    } else {
        String::new()
    };

    format!(
        r#"
window.thunder-window {{
    background: none;
    color: {ink};
    font-size: {font}px;
    border-radius: {window_radius}px;
}}
window.thunder-window.maximized,
window.thunder-window.fullscreen,
window.thunder-window.tiled {{ border-radius: 0; }}

/* Title bar: words, and only the arrows as pictures */
window.thunder-window > headerbar {{
    background: {chrome_bg};
    color: {ink};
    border: none;
    box-shadow: none;
    min-height: 40px;
    padding: 0 6px;
    border-radius: {window_radius}px {window_radius}px 0 0;
}}
window.thunder-window.maximized > headerbar {{ border-radius: 0; }}
window.thunder-window headerbar button {{
    background: none;
    border: none;
    box-shadow: none;
    color: {ink};
    font-weight: 500;
    min-height: 28px;
    min-width: 24px;
    padding: 0 9px;
    margin: 0;
    border-radius: {radius}px;
}}
window.thunder-window headerbar button:hover {{ background: alpha({ink}, 0.1); }}
window.thunder-window headerbar button:active,
window.thunder-window headerbar button:checked {{ background: alpha({ink}, 0.16); }}
window.thunder-window headerbar button:disabled {{ color: alpha({ink}, 0.35); }}
window.thunder-window headerbar windowcontrols button {{ padding: 0 4px; }}
window.thunder-window headerbar windowcontrols button > image {{ background: none; box-shadow: none; }}
.thunder-vim-badge {{ padding: 1px 7px; font-weight: 700; color: {on_mark}; background: {mark}; border-radius: {radius}px; }}
.thunder-busy > button {{ box-shadow: inset 0 -2px {mark}; }}

/* What is inside lets the ground through */
.thunder-window scrolledwindow,
.thunder-window viewport,
.thunder-window columnview,
.thunder-window columnview > listview,
.thunder-window gridview,
.thunder-window paned,
.thunder-tree,
.thunder-tree > row {{
    background: none;
    color: inherit;
}}
window.thunder-window paned > separator {{
    background: {line};
    box-shadow: none;
    margin: 0;
    padding: 0;
    min-width: 1px;
    min-height: 1px;
}}

/* Sidebar */
.thunder-sidebar {{ background: {chrome_bg}; padding: 2px 0 0 0; }}
.thunder-switch {{ margin: 0 6px 4px 6px; }}
.thunder-switch > button {{
    background: none;
    border: none;
    border-radius: 0;
    box-shadow: none;
    color: {faint};
    font-weight: 500;
    min-height: 26px;
    padding: 0 8px;
}}
.thunder-switch > button:hover {{ color: {ink}; }}
.thunder-switch > button:checked {{ color: {ink}; box-shadow: inset 0 -2px {mark}; }}
.thunder-section-label {{
    color: {faint};
    font-weight: 400;
    margin: 12px 0 2px 14px;
}}
.thunder-sidebar-row {{
    background: none;
    border: none;
    box-shadow: none;
    border-radius: 0;
    color: {ink};
    font-weight: 400;
    min-height: {side_height}px;
    margin: 0;
    padding: 0 14px;
}}
.thunder-sidebar-row:hover {{ background: alpha({ink}, 0.07); }}
.thunder-sidebar-row.thunder-sidebar-active {{ background: {ground_bg}; font-weight: 700; }}
.thunder-sidebar button.thunder-eject {{ padding: 0 8px; margin-right: 6px; min-height: 22px; min-width: 16px; }}
.thunder-sidebar-note {{ color: {faint}; margin-left: 14px; }}
.thunder-disk-box {{ color: {faint}; padding: 10px 14px 12px 14px; }}
.thunder-tree > row {{ border-radius: 0; margin: 0; padding: 0; color: {ink}; }}
.thunder-tree > row:hover {{ background: alpha({ink}, 0.07); }}
.thunder-tree > row:selected {{ background: {ground_bg}; color: {ink}; font-weight: 700; }}
.thunder-tree treeexpander {{ min-height: {side_height}px; border-spacing: 2px; }}
.thunder-tree treeexpander indent,
.thunder-tree treeexpander expander {{ min-width: 16px; }}

/* Measures */
.thunder-bar {{ min-height: 4px; }}
.thunder-bar trough {{ min-height: 4px; border: none; border-radius: 0; padding: 0; background: alpha({ink}, 0.16); }}
.thunder-bar progress {{ min-height: 4px; border: none; border-radius: 0; margin: 0; background: {ink}; }}
.thunder-bar.thunder-full progress {{ background: #e2593d; }}

/* The name of the folder is the headline of its files */
.thunder-pane {{ background: {ground_bg}; }}
.thunder-path-row {{ padding: 6px 14px 4px 10px; min-height: 36px; }}
.thunder-crumb {{
    background: none;
    border: none;
    box-shadow: none;
    border-radius: {radius}px;
    color: {faint};
    font-weight: 400;
    min-height: 24px;
    min-width: 0;
    padding: 0 4px;
}}
.thunder-crumb:hover {{ color: {ink}; background: alpha({ink}, 0.08); }}
.thunder-crumb-slash {{ color: alpha({ink}, 0.3); }}
.thunder-crumb.thunder-crumb-here {{ color: {ink}; font-size: 1.55em; font-weight: 800; }}
.thunder-path-row entry {{ min-height: 30px; }}
.thunder-path-sum {{ color: {faint}; }}
.thunder-pane-active .thunder-path-row {{ background: {mark}; color: {on_mark}; }}
.thunder-pane-active .thunder-crumb,
.thunder-pane-active .thunder-crumb.thunder-crumb-here,
.thunder-pane-active .thunder-crumb-slash,
.thunder-pane-active .thunder-path-sum {{ color: {on_mark}; }}
.thunder-pane-active .thunder-path-row button {{ color: {on_mark}; }}
.thunder-pane-idle .thunder-crumb.thunder-crumb-here {{ color: {faint}; }}

.thunder-tabbar {{ background: {chrome_bg}; padding: 0; }}
.thunder-tab {{ padding: 2px 4px 2px 10px; color: {faint}; border-right: 1px solid {line}; }}
.thunder-tab:hover {{ color: {ink}; }}
.thunder-tab-active {{ background: {ground_bg}; color: {ink}; font-weight: 600; }}
.thunder-tab button {{
    background: none;
    border: none;
    box-shadow: none;
    color: inherit;
    font-weight: inherit;
    min-height: 24px;
    min-width: 18px;
    padding: 0 4px;
    margin: 0;
}}

/* Files */
.thunder-pane columnview > header {{ background: none; border-bottom: 1px solid {line}; }}
.thunder-pane columnview > header > button {{
    background: none;
    border: none;
    border-radius: 0;
    box-shadow: none;
    color: {faint};
    font-weight: 400;
    min-height: 22px;
    padding: 0 8px;
}}
.thunder-pane columnview > header > button:hover {{ color: {ink}; }}
.thunder-pane columnview > header > button:first-child {{ padding-left: 14px; }}
.thunder-pane columnview > listview > row {{
    background: none;
    border: none;
    border-radius: 0;
    color: {ink};
    margin: 0;
    padding: 0;
    min-height: 24px;
}}
.thunder-pane columnview > listview > row > cell {{ border: none; margin: 0; padding: {row_pad}px 8px; min-height: 24px; }}
.thunder-pane columnview > listview > row > cell:first-child {{ padding-left: 14px; }}
.thunder-pane columnview > listview > row > cell:last-child {{ padding-right: 14px; }}
{zebra}
.thunder-pane columnview > listview > row:hover {{ background: alpha({ink}, 0.07); }}
.thunder-pane gridview > child {{ border: none; border-radius: {radius}px; color: {ink}; margin: 3px; padding: 0; }}
.thunder-pane gridview > child box {{ margin: 0; border-spacing: 0; }}
.thunder-pane gridview > child:hover {{ background: alpha({ink}, 0.07); }}
.thunder-pane gridview.thunder-compact > child {{ margin: 0; }}
.thunder-grid-card {{ padding: {grid_pad}px; }}
.thunder-compact-card {{ padding: {row_pad}px 10px; }}
.thunder-pane columnview > listview > row:selected,
.thunder-pane gridview > child:selected {{ background: {mark}; color: {on_mark}; }}
.thunder-pane-idle columnview > listview > row:selected,
.thunder-pane-idle gridview > child:selected {{ background: alpha({mark}, 0.26); color: {ink}; }}
.thunder-detail {{ color: {faint}; }}
row:selected .thunder-detail {{ color: inherit; }}
.thunder-cut {{ opacity: 0.45; }}
.thunder-hidden {{ opacity: 0.66; }}
.thunder-pane rubberband {{ background: alpha({mark}, 0.2); border: 1px solid {mark}; border-radius: 0; }}
.thunder-empty {{ color: {faint}; padding: 24px; }}

.thunder-filter-bar {{ padding: 2px 14px 8px 14px; }}
.thunder-notice {{ padding: 5px 14px; background: alpha({ink}, 0.08); }}

/* Preview */
.thunder-inspector {{ background: {chrome_bg}; padding: 6px 14px 12px 14px; }}
.thunder-inspector .thunder-section-label {{ margin-left: 0; }}
.thunder-inspector-preview {{ padding: 4px 0; }}
.thunder-inspector-text {{ font-family: monospace; font-size: 11px; padding: 8px; color: {ink}; background: {ground_bg}; }}
.thunder-inspector-text text {{ background: none; color: inherit; }}

/* Shelf, and the commands for what is selected */
.thunder-shelf {{ background: {raised}; color: {ink}; padding: 5px 8px 5px 14px; }}
.thunder-shelf-item {{ background: {ground}; border-radius: {radius}px; padding: 0 2px 0 6px; }}
.thunder-shelf-item button {{ padding: 0 4px; min-width: 16px; min-height: 24px; }}
.thunder-actions {{
    background: {chrome_bg};
    padding: 0 14px 0 6px;
    min-height: 32px;
    border-radius: 0 0 {window_radius}px {window_radius}px;
}}
window.thunder-window.maximized .thunder-actions {{ border-radius: 0; }}
.thunder-action {{
    background: none;
    border: none;
    box-shadow: none;
    color: {ink};
    font-weight: 500;
    border-radius: {radius}px;
    min-height: 24px;
    padding: 0 8px;
}}
.thunder-action:hover {{ background: alpha({ink}, 0.1); }}
.thunder-key {{ color: {faint}; font-weight: 400; }}
.thunder-status {{ color: {faint}; }}
.thunder-status-selected {{ color: {ink}; }}

.thunder-terminal-drawer {{ background: {chrome_bg}; border-top: 1px solid {line}; }}
.thunder-terminal-view {{ font-family: monospace; padding: 6px 14px; color: {ink}; background: none; }}
.thunder-terminal-view text {{ background: none; color: inherit; }}

/* Menus, dialogs and messages */
window.thunder-window popover > contents,
window.thunder-dialog popover > contents {{
    background: {raised};
    color: {ink};
    border: 1px solid {line};
    border-radius: {radius}px;
    box-shadow: 0 3px 10px rgba(0, 0, 0, 0.28);
}}
window.thunder-window popover > arrow,
window.thunder-dialog popover > arrow {{ background: {raised}; border: 1px solid {line}; }}
window.thunder-window popover modelbutton {{ min-height: 26px; border-radius: {radius}px; }}
window.thunder-window popover modelbutton:hover,
window.thunder-window popover modelbutton:selected {{ background: {mark}; color: {on_mark}; }}
window.thunder-window popover modelbutton:hover accelerator,
window.thunder-window popover modelbutton:selected accelerator {{ color: inherit; }}
window.thunder-window popover separator {{ margin: 3px 0; background: {line}; }}
.thunder-popover-section {{ color: {faint}; margin-top: 6px; }}
window.thunder-dialog {{ background: {raised}; color: {ink}; font-size: {font}px; }}
window.thunder-dialog headerbar {{ background: {raised}; color: {ink}; border: none; box-shadow: none; }}
window.thunder-dialog button,
window.thunder-window popover dropdown > button,
.thunder-notice button,
.thunder-filter-bar button,
.thunder-terminal-drawer button {{
    background: alpha({ink}, 0.1);
    color: {ink};
    border: none;
    box-shadow: none;
    border-radius: {radius}px;
}}
window.thunder-dialog button:hover,
window.thunder-window popover dropdown > button:hover,
.thunder-notice button:hover,
.thunder-filter-bar button:hover,
.thunder-terminal-drawer button:hover {{ background: alpha({ink}, 0.18); }}
.thunder-filter-bar button:checked {{ background: {mark}; color: {on_mark}; }}
window.thunder-dialog button.flat,
.thunder-filter-bar button.flat,
.thunder-terminal-drawer button.flat,
window.thunder-dialog windowcontrols button {{ background: none; }}
window.thunder-dialog check,
window.thunder-dialog radio {{ background: {ground}; border-color: {faint}; box-shadow: none; }}
window.thunder-dialog columnview > header > button {{ background: none; color: {faint}; font-weight: 400; border-radius: 0; }}
window.thunder-window entry,
window.thunder-dialog entry,
window.thunder-dialog spinbutton,
window.thunder-dialog textview,
window.thunder-dialog list,
window.thunder-dialog listview,
window.thunder-dialog columnview {{
    background: {ground};
    color: {ink};
    border-radius: {radius}px;
}}
window.thunder-window entry,
window.thunder-dialog entry,
window.thunder-dialog spinbutton {{ border: 1px solid {line}; box-shadow: none; }}
window.thunder-window entry:focus-within,
window.thunder-dialog entry:focus-within {{ border-color: {faint}; outline: none; }}
window.thunder-dialog textview text,
window.thunder-dialog columnview listview {{ background: none; }}
window.thunder-dialog listview > row:selected,
window.thunder-dialog list > row:selected {{ background: {mark}; color: {on_mark}; }}
window.thunder-window selection,
window.thunder-dialog selection {{ background: {mark}; color: {on_mark}; }}
window.thunder-dialog button.suggested-action {{ background: {mark}; color: {on_mark}; border-color: {mark}; }}
window.thunder-window switch,
window.thunder-dialog switch {{ background: alpha({ink}, 0.22); border: none; }}
window.thunder-window switch > slider,
window.thunder-dialog switch > slider,
window.thunder-window scale > trough > slider {{ background: {ink}; border: none; box-shadow: none; }}
window.thunder-window scale > trough {{ background: alpha({ink}, 0.22); border: none; min-height: 4px; }}
window.thunder-window scale > trough > highlight {{ min-height: 4px; }}
window.thunder-window switch:checked,
window.thunder-dialog switch:checked,
window.thunder-window scale highlight {{ background: {mark}; border-color: {mark}; }}
window.thunder-dialog check:checked,
window.thunder-dialog radio:checked {{ background: {mark}; color: {on_mark}; border-color: {mark}; }}
.thunder-toast {{
    background: {ink};
    color: {ground};
    border-radius: {radius}px;
    padding: 6px 6px 6px 14px;
}}
.thunder-toast button {{ background: none; border: none; box-shadow: none; color: inherit; font-weight: 700; }}
.thunder-toast button:hover {{ background: alpha({ground}, 0.15); }}
.thunder-jobs {{ padding: 6px; }}

/* Where dragged files would go */
.thunder-drop {{ box-shadow: inset 0 0 0 2px {mark}; }}
window.thunder-window button:drop(active),
.thunder-tab:drop(active) {{ color: inherit; box-shadow: inset 0 0 0 2px {mark}; }}
.thunder-files.thunder-drop-inside {{ background: none; box-shadow: none; }}
.thunder-drag {{ background: none; }}
.thunder-drag label {{ background: {mark}; color: {on_mark}; padding: 1px 6px; font-weight: 700; border-radius: {radius}px; }}

window.thunder-window *:focus-visible,
window.thunder-dialog *:focus-visible {{ outline-color: {faint}; }}
.thunder-pane row:selected:focus-visible,
.thunder-pane child:selected:focus-visible {{ outline-color: {on_mark}; }}

popover button.thunder-swatch-btn,
button.thunder-swatch-btn {{
    background: none;
    border: none;
    box-shadow: none;
    min-width: 20px;
    min-height: 20px;
    padding: 2px;
    border-radius: {radius}px;
}}
button.thunder-swatch-btn:hover {{ background: alpha({ink}, 0.14); }}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How well two colors can be told apart, from 1 to 21, as defined by the W3C.
    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let light = |c: Rgb| {
            let [r, g, b] = c.map(|v| {
                let v = v as f64 / 255.0;
                if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
        };
        let (a, b) = (light(a), light(b));
        a.max(b) / a.min(b)
    }

    #[test]
    fn text_can_be_read_in_every_theme() {
        for p in PALETTES {
            for on in [p.chrome, p.ground, p.raised] {
                assert!(contrast(p.ink, on) >= 7.0, "{} ink {:.1}", p.id, contrast(p.ink, on));
                assert!(contrast(p.faint, on) >= 4.5, "{} faint {:.1}", p.id, contrast(p.faint, on));
            }
            assert!(contrast(p.mark, ink_on(p.mark)) >= 7.0, "{} mark", p.id);
        }
        for (id, _, rgb) in ACCENTS.iter().skip(1) {
            assert!(contrast(*rgb, ink_on(*rgb)) >= 4.5, "accent {id}");
        }
    }

    #[test]
    fn options_reach_the_style_sheet() {
        let css = build_theme_css(&ThemeOptions { opacity: 0.75, alternating_rows: true, ..Default::default() });
        assert!(css.contains("alpha(rgb(47, 55, 53), 0.750)") && css.contains("nth-child(even)"));
        assert!(!build_theme_css(&ThemeOptions::default()).contains("nth-child(even)"));
        let system = build_theme_css(&ThemeOptions { preset: "system".into(), ..Default::default() });
        assert!(system.contains("@theme_selected_bg_color"));
        let green = build_theme_css(&ThemeOptions { accent: "green".into(), ..Default::default() });
        assert!(green.contains("background: rgb(156, 191, 92)"));
    }
}
