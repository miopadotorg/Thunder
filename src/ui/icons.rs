// src/ui/icons.rs — Thunder's own pictures of folders and files
//
// A folder shows how full it is, and a file carries its extension on a plate in the color of its
// kind, so that a list can be read without reading the names.
use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::rc::Rc;

use gtk4::{cairo, gdk, glib};

use crate::fs::{FileEntry, FileKind};
use crate::ui::theme::{ink_on, Rgb};

/// How much is in a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fill {
    /// Not counted, or not known yet.
    Closed,
    Empty,
    Some,
    Many,
}

impl Fill {
    pub fn of(count: usize) -> Self {
        match count {
            0 => Fill::Empty,
            1..=20 => Fill::Some,
            _ => Fill::Many,
        }
    }
}

/// What the front of one of the user's standard folders shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sign {
    Home,
    Desktop,
    Documents,
    Download,
    Music,
    Pictures,
    Videos,
}

impl Sign {
    pub fn for_icon(name: &str) -> Option<Self> {
        Some(match name {
            "user-home" => Sign::Home,
            "user-desktop" => Sign::Desktop,
            "folder-documents" => Sign::Documents,
            "folder-download" => Sign::Download,
            "folder-music" => Sign::Music,
            "folder-pictures" => Sign::Pictures,
            "folder-videos" => Sign::Videos,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Text,
    Document,
    Sheet,
    Slides,
    Image,
    Audio,
    Video,
    Archive,
    Code,
    Data,
    Program,
    Disk,
    Font,
    Other,
}

const CODE: &[&str] = &[
    "rs", "py", "js", "ts", "jsx", "tsx", "c", "h", "cc", "cpp", "hpp", "cs", "go", "java", "kt", "rb", "php", "swift", "lua",
    "pl", "sh", "bash", "zsh", "fish", "html", "htm", "css", "scss", "sql", "vue", "dart", "ex", "hs", "ml", "nim", "zig", "asm",
];
const DATA: &[&str] = &["json", "toml", "yaml", "yml", "xml", "ini", "conf", "cfg", "env", "lock", "desktop", "service", "db", "sqlite"];
const SHEETS: &[&str] = &["ods", "xls", "xlsx", "csv", "tsv", "numbers"];
const SLIDES: &[&str] = &["odp", "ppt", "pptx", "key"];
const DOCUMENTS: &[&str] = &["pdf", "odt", "doc", "docx", "rtf", "epub", "mobi", "djvu", "ps", "tex", "pages"];
const DISKS: &[&str] = &["iso", "img", "qcow2", "vdi", "vmdk", "dmg"];
const PROGRAMS: &[&str] = &["exe", "msi", "appimage", "deb", "rpm", "flatpak", "apk", "jar", "bin", "run", "so"];
const ARCHIVES: &[&str] = &["zip", "tar", "gz", "tgz", "xz", "bz2", "zst", "7z", "rar", "lz4", "cpio"];

impl Family {
    fn of(ext: &str, mime: &str, executable: bool) -> Self {
        let listed = [
            (CODE, Family::Code),
            (DATA, Family::Data),
            (SHEETS, Family::Sheet),
            (SLIDES, Family::Slides),
            (DOCUMENTS, Family::Document),
            (DISKS, Family::Disk),
            (PROGRAMS, Family::Program),
            (ARCHIVES, Family::Archive),
        ];
        if let Some((_, family)) = listed.iter().find(|(list, _)| list.contains(&ext)) {
            return *family;
        }
        match mime.split('/').next() {
            Some("image") => Family::Image,
            Some("audio") => Family::Audio,
            Some("video") => Family::Video,
            Some("font") => Family::Font,
            _ if executable => Family::Program,
            Some("text") => Family::Text,
            _ => Family::Other,
        }
    }

    fn rgb(self) -> Rgb {
        match self {
            Family::Text => [0x6b, 0x77, 0x70],
            Family::Document => [0xb3, 0x45, 0x2e],
            Family::Sheet => [0x3c, 0x7c, 0x4b],
            Family::Slides => [0xa8, 0x64, 0x1c],
            Family::Image => [0x8c, 0x4b, 0x79],
            Family::Audio => [0x5c, 0x58, 0xa0],
            Family::Video => [0x2b, 0x77, 0x80],
            Family::Archive => [0x7d, 0x62, 0x40],
            Family::Code => [0x35, 0x66, 0x98],
            Family::Data => [0x50, 0x6a, 0x7c],
            Family::Program => [0x26, 0x28, 0x24],
            Family::Disk => [0x58, 0x5f, 0x58],
            Family::Font => [0x76, 0x50, 0x8c],
            Family::Other => [0x7b, 0x80, 0x78],
        }
    }
}

/// What is drawn for a file: its family, and at most four letters.
pub fn plate(entry: &FileEntry) -> (Family, String) {
    let name = entry.name.to_lowercase();
    // A dot at the start hides a file and does not begin an extension.
    let ext = name.trim_start_matches('.').rsplit_once('.').map_or("", |(stem, ext)| if stem.is_empty() { "" } else { ext });
    let usual = !ext.is_empty() && ext.chars().count() <= 10 && ext.chars().all(char::is_alphanumeric) && ext.chars().any(char::is_alphabetic);
    let ext = if usual { ext } else { "" };
    let family = Family::of(ext, &entry.mime, entry.is_executable);
    let text = match ext {
        "" if family == Family::Program => "RUN".into(),
        "gz" | "xz" | "bz2" | "zst" if name.contains(".tar.") => "TAR".into(),
        "appimage" => "APP".into(),
        "markdown" => "MD".into(),
        _ => ext.to_uppercase().chars().take(4).collect(),
    };
    (family, text)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Folder(Rgb, Fill, Option<Sign>, u32),
    File(Family, String, bool, u32),
    Dot(Rgb, bool, u32),
}

/// Pictures drawn so far. There are few different ones, however many files there are.
#[derive(Clone, Default)]
pub struct Icons(Rc<RefCell<HashMap<Key, gdk::MemoryTexture>>>);

impl Icons {
    pub fn folder(&self, rgb: Rgb, fill: Fill, sign: Option<Sign>, px: u32) -> gdk::MemoryTexture {
        self.get(Key::Folder(rgb, fill, sign, px), px, |c, s| draw_folder(c, s, rgb, fill, sign))
    }

    /// `size` is how large it looks and `px` how many pixels it has, which is more on sharp screens.
    pub fn file(&self, entry: &FileEntry, size: i32, px: u32) -> gdk::MemoryTexture {
        let (family, text) = plate(entry);
        let small = size < 44;
        self.get(Key::File(family, text.clone(), small, px), px, |c, s| {
            if small { draw_plate(c, s, family, &text) } else { draw_sheet(c, s, family, &text) }
        })
    }

    /// A color to choose.
    pub fn dot(&self, rgb: Rgb, chosen: bool, px: u32) -> gdk::MemoryTexture {
        self.get(Key::Dot(rgb, chosen, px), px, |c, s| {
            let edge = if chosen { 0.0 } else { 0.12 * s };
            set(c, rgb, 1.0);
            c.rectangle(edge, edge, s - 2.0 * edge, s - 2.0 * edge);
            c.fill()?;
            if chosen {
                set(c, ink_on(rgb), 1.0);
                c.set_line_width(0.12 * s);
                c.move_to(0.24 * s, 0.52 * s);
                c.line_to(0.43 * s, 0.70 * s);
                c.line_to(0.77 * s, 0.31 * s);
                c.stroke()?;
            }
            Ok(())
        })
    }

    fn get(&self, key: Key, px: u32, draw: impl FnOnce(&cairo::Context, f64) -> Result<(), cairo::Error>) -> gdk::MemoryTexture {
        if let Some(t) = self.0.borrow().get(&key) {
            return t.clone();
        }
        let t = paint(px.clamp(8, 1024), draw);
        self.0.borrow_mut().insert(key, t.clone());
        t
    }
}

fn paint(px: u32, draw: impl FnOnce(&cairo::Context, f64) -> Result<(), cairo::Error>) -> gdk::MemoryTexture {
    let n = px as i32;
    let mut stride = n as usize * 4;
    let pixels = cairo::ImageSurface::create(cairo::Format::ARgb32, n, n).ok().and_then(|mut surface| {
        // A picture that could not be finished is better than none.
        let _ = cairo::Context::new(&surface).and_then(|c| draw(&c, px as f64));
        stride = surface.stride() as usize;
        surface.data().ok().map(|d| d.to_vec())
    });
    let pixels = pixels.unwrap_or_else(|| vec![0; stride * n as usize]);
    // Cairo keeps pixels as numbers, so their order in memory depends on the machine.
    let format = if cfg!(target_endian = "little") {
        gdk::MemoryFormat::B8g8r8a8Premultiplied
    } else {
        gdk::MemoryFormat::A8r8g8b8Premultiplied
    };
    gdk::MemoryTexture::new(n, n, format, &glib::Bytes::from_owned(pixels), stride)
}

const PAPER: Rgb = [0xf1, 0xee, 0xe0];

fn set(c: &cairo::Context, [r, g, b]: Rgb, alpha: f64) {
    c.set_source_rgba(r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, alpha);
}

/// Mixes in black (below zero) or white.
fn shade(rgb: Rgb, by: f64) -> Rgb {
    let to = if by < 0.0 { 0.0 } else { 255.0 };
    rgb.map(|v| (v as f64 + (to - v as f64) * by.abs()).round() as u8)
}

fn polygon(c: &cairo::Context, s: f64, points: &[(f64, f64)]) {
    points.iter().for_each(|(x, y)| c.line_to(x * s, y * s));
    c.close_path();
}

fn draw_folder(c: &cairo::Context, s: f64, rgb: Rgb, fill: Fill, sign: Option<Sign>) -> Result<(), cairo::Error> {
    // Edges on whole pixels stay sharp at small sizes.
    let at = |v: f64| (v * s).round() / s;
    let (left, right, top, bottom) = (at(0.05), at(0.95), at(0.14), at(0.86));
    let (shoulder, front) = (at(0.25), at(0.42));
    let hollow = fill == Fill::Empty;
    set(c, shade(rgb, -0.34), if hollow { 0.45 } else { 1.0 });
    polygon(c, s, &[(left, shoulder), (0.50, shoulder), (0.58, top), (0.86, top), (right, shoulder), (right, bottom), (left, bottom)]);
    c.fill()?;
    let sheet = |x0: f64, x1: f64, y: f64, rgb: Rgb| {
        set(c, rgb, 1.0);
        c.rectangle(at(x0) * s, at(y) * s, (at(x1) - at(x0)) * s, (front - at(y) + 0.02) * s);
        c.fill()
    };
    if fill == Fill::Many {
        sheet(0.24, 0.89, 0.19, shade(PAPER, -0.22))?;
        sheet(0.16, 0.82, 0.25, shade(PAPER, -0.1))?;
    }
    if matches!(fill, Fill::Some | Fill::Many) {
        sheet(0.11, 0.74, 0.32, PAPER)?;
    }
    set(c, rgb, 1.0);
    if hollow {
        // Nothing in it: only the edge of the front is there.
        let line = (0.05 * s).round().max(1.0);
        let (x, y) = (left * s + line / 2.0, front * s + line / 2.0);
        c.set_line_width(line);
        c.rectangle(x, y, (right - left) * s - line, (bottom - front) * s - line);
        c.stroke()?;
    } else {
        polygon(c, s, &[(left, front), (right, front), (right, bottom), (left, bottom)]);
        c.fill()?;
    }
    if let Some(sign) = sign {
        set(c, if hollow { rgb } else { shade(rgb, -0.48) }, 1.0);
        draw_sign(c, s, sign)?;
    }
    Ok(())
}

/// Draws into the lower part of a folder, around the point (0.5, 0.64).
fn draw_sign(c: &cairo::Context, s: f64, sign: Sign) -> Result<(), cairo::Error> {
    let line = (0.05 * s).max(1.4);
    c.set_line_width(line);
    match sign {
        Sign::Home => {
            polygon(c, s, &[(0.5, 0.48), (0.68, 0.64), (0.62, 0.64), (0.62, 0.79), (0.38, 0.79), (0.38, 0.64), (0.32, 0.64)]);
            c.fill()
        }
        Sign::Desktop => {
            c.rectangle(0.32 * s, 0.51 * s, 0.36 * s, 0.21 * s);
            c.stroke()?;
            c.rectangle(0.41 * s, 0.76 * s, 0.18 * s, 0.04 * s);
            c.fill()
        }
        Sign::Documents => {
            for (y, to) in [(0.54, 0.68), (0.64, 0.68), (0.74, 0.56)] {
                c.move_to(0.32 * s, y * s);
                c.line_to(to * s, y * s);
            }
            c.stroke()
        }
        Sign::Download => {
            polygon(c, s, &[(0.45, 0.48), (0.55, 0.48), (0.55, 0.62), (0.66, 0.62), (0.5, 0.79), (0.34, 0.62), (0.45, 0.62)]);
            c.fill()
        }
        Sign::Music => {
            c.arc(0.42 * s, 0.74 * s, 0.065 * s, 0.0, 2.0 * PI);
            c.fill()?;
            c.move_to(0.475 * s, 0.74 * s);
            c.line_to(0.475 * s, 0.51 * s);
            c.line_to(0.62 * s, 0.57 * s);
            c.stroke()
        }
        Sign::Pictures => {
            polygon(c, s, &[(0.3, 0.78), (0.44, 0.57), (0.52, 0.68), (0.58, 0.61), (0.7, 0.78)]);
            c.fill()?;
            c.arc(0.63 * s, 0.53 * s, 0.045 * s, 0.0, 2.0 * PI);
            c.fill()
        }
        Sign::Videos => {
            polygon(c, s, &[(0.41, 0.5), (0.66, 0.64), (0.41, 0.78)]);
            c.fill()
        }
    }
}

/// Letters in the middle of a box, as wide as it allows but not taller than `tall`.
fn letters(c: &cairo::Context, text: &str, (x, y, w, h): (f64, f64, f64, f64), tall: f64, rgb: Rgb) -> Result<(), cairo::Error> {
    c.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    c.set_font_size(100.0);
    let e = c.text_extents(text)?;
    // Short names are not blown up, so that all plates look alike.
    let size = (100.0 * w / e.width().max(1.0)).min(tall * 1.37);
    c.set_font_size(size);
    let (e, capital) = (c.text_extents(text)?, c.text_extents("H")?);
    set(c, rgb, 1.0);
    c.move_to(x + (w - e.width()) / 2.0 - e.x_bearing(), (y + (h + capital.height()) / 2.0).round());
    c.show_text(text)
}

/// The picture for small sizes: nothing but the plate.
fn draw_plate(c: &cairo::Context, s: f64, family: Family, text: &str) -> Result<(), cairo::Error> {
    if text.is_empty() {
        let (x, y, w, h) = ((0.17 * s).round(), (0.06 * s).round(), (0.66 * s).round(), (0.88 * s).round());
        set(c, [0, 0, 0], 0.3);
        c.rectangle(x - 1.0, y - 1.0, w + 2.0, h + 2.0);
        c.fill()?;
        set(c, PAPER, 1.0);
        c.rectangle(x, y, w, h);
        c.fill()?;
        set(c, family.rgb(), 0.75);
        for i in 0..4 {
            let wide = if i == 3 { 0.24 } else { 0.42 };
            c.rectangle((0.29 * s).round(), ((0.24 + 0.16 * i as f64) * s).round(), (wide * s).round(), (0.06 * s).round().max(1.0));
        }
        return c.fill();
    }
    let (x, y, w, h) = ((0.02 * s).round(), (0.2 * s).round(), (0.96 * s).round(), (0.6 * s).round());
    set(c, family.rgb(), 1.0);
    c.rectangle(x, y, w, h);
    c.fill()?;
    let ink = if family == Family::Program { [0xf2, 0xc2, 0x30] } else { [0xff, 0xff, 0xfa] };
    letters(c, text, (x + 0.06 * s, y, w - 0.12 * s, h), h * 0.66, ink)
}

/// The picture for large sizes: a sheet with a plate that sticks out at its side.
fn draw_sheet(c: &cairo::Context, s: f64, family: Family, text: &str) -> Result<(), cairo::Error> {
    let (x0, x1, y0, y1) = ((0.2 * s).round(), (0.86 * s).round(), (0.06 * s).round(), (0.94 * s).round());
    // Marks the sheet off from a light background.
    set(c, [0, 0, 0], 0.22);
    c.rectangle(x0 - 1.0, y0 - 1.0, x1 - x0 + 2.0, y1 - y0 + 2.0);
    c.fill()?;
    set(c, PAPER, 1.0);
    c.rectangle(x0, y0, x1 - x0, y1 - y0);
    c.fill()?;
    draw_content(c, s, family, text.is_empty())?;
    if text.is_empty() {
        return Ok(());
    }
    let (x, y, w, h) = ((0.07 * s).round(), (0.60 * s).round(), (0.62 * s).round(), (0.24 * s).round());
    set(c, family.rgb(), 1.0);
    c.rectangle(x, y, w, h);
    c.fill()?;
    let ink = if family == Family::Program { [0xf2, 0xc2, 0x30] } else { [0xff, 0xff, 0xfa] };
    letters(c, text, (x + 0.06 * s, y, w - 0.12 * s, h), h * 0.56, ink)
}

/// A hint of what is on the sheet.
fn draw_content(c: &cairo::Context, s: f64, family: Family, tall: bool) -> Result<(), cairo::Error> {
    set(c, family.rgb(), if family == Family::Program { 0.55 } else { 0.5 });
    let bar = |x: f64, y: f64, w: f64, h: f64| c.rectangle((x * s).round(), (y * s).round(), (w * s).round().max(1.0), (h * s).round().max(1.0));
    match family {
        Family::Text | Family::Document | Family::Other => {
            let rows = if tall { 8 } else { 5 };
            for i in 0..rows {
                let w = if i == rows - 1 || i % 4 == 2 { 0.28 } else { 0.44 };
                bar(0.31, 0.16 + 0.085 * i as f64, w, 0.025);
            }
        }
        Family::Code | Family::Data => {
            for (i, (x, w)) in [(0.31, 0.22), (0.38, 0.3), (0.45, 0.2), (0.38, 0.15), (0.31, 0.1)].into_iter().enumerate() {
                bar(x, 0.16 + 0.085 * i as f64, w, 0.03);
            }
        }
        Family::Sheet => {
            for row in 0..4 {
                for column in 0..3 {
                    bar(0.31 + 0.155 * column as f64, 0.15 + 0.105 * row as f64, 0.13, if row == 0 { 0.08 } else { 0.06 });
                }
            }
        }
        Family::Slides => {
            bar(0.31, 0.16, 0.44, 0.3);
            c.fill()?;
            set(c, PAPER, 1.0);
            bar(0.37, 0.36, 0.06, 0.06);
            bar(0.47, 0.29, 0.06, 0.13);
            bar(0.57, 0.22, 0.06, 0.2);
        }
        Family::Image => {
            polygon(c, s, &[(0.28, 0.54), (0.46, 0.28), (0.56, 0.42), (0.63, 0.34), (0.78, 0.54)]);
            c.new_sub_path();
            c.arc(0.68 * s, 0.22 * s, 0.05 * s, 0.0, 2.0 * PI);
        }
        Family::Audio => {
            for (i, h) in [0.08, 0.2, 0.34, 0.16, 0.28, 0.38, 0.22, 0.1].into_iter().enumerate() {
                bar(0.3 + 0.06 * i as f64, 0.33 - h / 2.0, 0.035, h);
            }
        }
        Family::Video => {
            polygon(c, s, &[(0.43, 0.17), (0.68, 0.33), (0.43, 0.49)]);
        }
        Family::Archive => {
            for i in 0..6 {
                bar(if i % 2 == 0 { 0.47 } else { 0.53 }, 0.06 + 0.08 * i as f64, 0.06, 0.08);
            }
        }
        Family::Program => {
            c.set_line_width(0.045 * s);
            c.move_to(0.32 * s, 0.2 * s);
            c.line_to(0.44 * s, 0.31 * s);
            c.line_to(0.32 * s, 0.42 * s);
            c.stroke()?;
            bar(0.49, 0.41, 0.2, 0.045);
        }
        Family::Disk => {
            c.set_line_width(0.1 * s);
            c.arc(0.53 * s, 0.33 * s, 0.13 * s, 0.0, 2.0 * PI);
            return c.stroke();
        }
        Family::Font => {
            return letters(c, "Aa", (0.3 * s, 0.14 * s, 0.46 * s, 0.38 * s), 0.3 * s, family.rgb());
        }
    }
    c.fill()
}

/// Whether Thunder has a picture for this, or the desktop's own has to do.
pub fn can_draw(entry: &FileEntry) -> bool {
    !matches!(entry.kind, FileKind::BrokenSymlink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::scanner::build_entry;

    fn plate_of(name: &str) -> (Family, String) {
        plate(&build_entry(format!("/x/{name}").into(), None, false, &mut 0))
    }

    #[test]
    fn plates_name_the_extension() {
        assert_eq!(plate_of("a.PDF"), (Family::Document, "PDF".into()));
        assert_eq!(plate_of("backup.tar.gz"), (Family::Archive, "TAR".into()));
        assert_eq!(plate_of("x.gz"), (Family::Archive, "GZ".into()));
        assert_eq!(plate_of("film.torrent").1, "TORR");
        for none in ["README", ".bashrc", "v1.2", "notes.", "what. a name"] {
            assert_eq!(plate_of(none).1, "", "{none}");
        }
    }

    #[test]
    fn drawings_have_the_size_asked_for() {
        use gtk4::prelude::{TextureExt, TextureExtManual};
        let icons = Icons::default();
        for px in [16, 24, 96] {
            assert_eq!(icons.folder([200, 120, 90], Fill::Many, Some(Sign::Music), px).width(), px as i32);
            let t = icons.file(&build_entry("/a.rs".into(), None, false, &mut 0), px as i32, px);
            let mut pixels = vec![0u8; (px * px * 4) as usize];
            t.download(&mut pixels, px as usize * 4);
            let middle = (px * (px / 2) + px / 2) as usize * 4;
            assert!(pixels[middle + 3] == 255 && pixels[3] == 0, "solid in the middle, clear at the corner");
        }
    }
}
