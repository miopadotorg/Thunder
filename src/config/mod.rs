// src/config/mod.rs — XDG Base Directory paths, TOML AppConfig, bookmarks, and session state
pub mod actions;
pub mod folder_colors;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, ThunderError};
use crate::fs::thumbnail::ThumbnailConfig;
use crate::fs::{SortColumn, SortOrder};

pub const DEFAULT_CONFIG_TOML: &str = include_str!("../../config/thunder.toml");
pub const DEFAULT_ACTIONS_TOML: &str = include_str!("../../config/actions.toml");

/// How the trash is written in the path bar, in saved sessions and on the command line.
/// The theme a new installation starts with.
pub const DEFAULT_THEME: &str = "storm";
pub const DEFAULT_RADIUS: u32 = 2;

/// Themes of earlier versions. Their settings were made for frosted glass and dark blue, so the
/// new themes start from their own.
fn replace_old_theme(theme: &mut String, opacity: &mut f64, radius: &mut u32, zebra: &mut bool) {
    match theme.to_ascii_lowercase().as_str() {
        "native" => *theme = "system".into(),
        "tahoe" | "obsidian" | "midnight" | "aurora" | "rose" => {
            (*theme, *opacity, *radius, *zebra) = (DEFAULT_THEME.into(), 1.0, DEFAULT_RADIUS, false);
        }
        _ => {}
    }
}

pub const TRASH_URI: &str = "trash:///";

#[derive(Debug, Clone)]
pub struct XdgPaths {
    pub config_dir: PathBuf,
    pub config_file: PathBuf,
    pub actions_file: PathBuf,
    pub bookmarks_file: PathBuf,
    pub folder_colors_file: PathBuf,
    pub state_dir: PathBuf,
    pub session_file: PathBuf,
    pub trash_dir: PathBuf,
    pub thumbnails_dir: PathBuf,
}

impl XdgPaths {
    pub fn resolve() -> Self {
        let base_config = dirs::config_dir().unwrap_or_else(|| PathBuf::from("/tmp/.config"));
        let base_state = dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(|| PathBuf::from("/tmp/.local/state"));
        let base_data = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("/tmp/.local/share"));
        let base_cache = dirs::cache_dir().unwrap_or_else(|| PathBuf::from("/tmp/.cache"));

        let config_dir = base_config.join("thunder-fm");
        let state_dir = base_state.join("thunder-fm");

        Self {
            config_file: config_dir.join("thunder.toml"),
            actions_file: config_dir.join("actions.toml"),
            bookmarks_file: config_dir.join("bookmarks.json"),
            folder_colors_file: config_dir.join("folder_colors.json"),
            config_dir,
            session_file: state_dir.join("session.json"),
            state_dir,
            trash_dir: base_data.join("Trash"),
            thumbnails_dir: base_cache.join("thumbnails"),
        }
    }

    pub fn thunar_uca_xml() -> Option<PathBuf> {
        dirs::config_dir().map(|c| c.join("Thunar").join("uca.xml"))
    }
}

/// One key combination or several, as in `rename = "F2"` or `reload = ["F5", "Ctrl+R"]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum KeyBinding {
    One(String),
    Many(Vec<String>),
}

impl KeyBinding {
    pub fn keys(&self) -> &[String] {
        match self {
            KeyBinding::One(k) => std::slice::from_ref(k),
            KeyBinding::Many(k) => k,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub view_mode: String,
    pub show_hidden: bool,
    pub vim_mode: bool,
    pub dual_pane_default: bool,
    pub sidebar_visible: bool,
    pub sidebar_mode: String,
    pub icon_size_list: i32,
    pub icon_size_grid: i32,
    pub sort_column: String,
    pub sort_order: String,
    pub folders_first: bool,
    /// Open items with one click instead of two.
    pub single_click: bool,
    /// Show how many items each folder holds in the Size column.
    pub folder_item_counts: bool,

    pub thumbnails_enabled: bool,
    pub thumbnail_max_file_bytes: u64,
    pub thumbnail_max_dimension: u32,
    pub thumbnail_max_workers: usize,

    pub remote_timeout_ms: u64,

    pub terminal_shell: String,
    pub terminal_font_size: u32,

    pub window_opacity: f64,
    #[serde(alias = "glass_theme")]
    pub theme: String,
    /// "thunder" for the program's own pictures of files, "system" for those of the icon theme.
    pub icons: String,
    pub accent_color: String,
    pub corner_radius: u32,
    pub font_size: u32,
    pub alternating_rows: bool,
    pub default_folder_color: String,
    pub compact_rows: bool,
    pub preview_visible: bool,
    pub sidebar_width: i32,

    pub window_width: i32,
    pub window_height: i32,

    /// Changed key combinations by command name. An empty text removes a command's keys.
    pub shortcuts: std::collections::BTreeMap<String, KeyBinding>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            view_mode: "list".into(),
            show_hidden: false,
            vim_mode: false,
            dual_pane_default: false,
            sidebar_visible: true,
            sidebar_mode: "places".into(),
            icon_size_list: 24,
            icon_size_grid: 96,
            sort_column: "name".into(),
            sort_order: "asc".into(),
            folders_first: true,
            single_click: false,
            folder_item_counts: true,
            thumbnails_enabled: true,
            thumbnail_max_file_bytes: 128 << 20,
            thumbnail_max_dimension: 20_000,
            thumbnail_max_workers: 2,
            remote_timeout_ms: 2500,
            terminal_shell: String::new(),
            terminal_font_size: 11,
            window_opacity: 1.0,
            theme: DEFAULT_THEME.into(),
            icons: "thunder".into(),
            accent_color: "default".into(),
            corner_radius: DEFAULT_RADIUS,
            font_size: 13,
            alternating_rows: false,
            default_folder_color: "system".into(),
            compact_rows: false,
            preview_visible: false,
            sidebar_width: 240,
            window_width: 1280,
            window_height: 780,
            shortcuts: Default::default(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(paths: &XdgPaths) -> Self {
        Self::load(paths).0
    }

    /// Reads the configuration. A file that cannot be used is left alone, and the second value
    /// says what is wrong with it.
    pub fn load(paths: &XdgPaths) -> (Self, Option<String>) {
        let (mut cfg, problem) = match std::fs::read_to_string(&paths.config_file) {
            Ok(raw) => match toml::from_str::<Self>(&raw) {
                Ok(cfg) => (cfg, None),
                Err(e) => (Self::default(), Some(format!("thunder.toml was ignored: {}", e.message()))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = atomic_write(&paths.config_file, DEFAULT_CONFIG_TOML.as_bytes());
                (Self::default(), None)
            }
            Err(e) => (Self::default(), Some(format!("thunder.toml was ignored: {e}"))),
        };
        replace_old_theme(&mut cfg.theme, &mut cfg.window_opacity, &mut cfg.corner_radius, &mut cfg.alternating_rows);
        cfg.icon_size_list = cfg.icon_size_list.clamp(16, 64);
        cfg.icon_size_grid = cfg.icon_size_grid.clamp(48, 256);
        cfg.terminal_font_size = cfg.terminal_font_size.clamp(6, 32);
        (cfg, problem)
    }

    /// The shell for the terminal drawer: the configured one, or else the user's own.
    pub fn shell(&self) -> String {
        [self.terminal_shell.clone(), std::env::var("SHELL").unwrap_or_default()]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".into())
    }

    pub fn save(&self, paths: &XdgPaths) -> Result<()> {
        let raw =
            toml::to_string_pretty(self).map_err(|e| ThunderError::Config(e.to_string()))?;
        atomic_write(&paths.config_file, raw.as_bytes())
    }

    pub fn thumbnail_config(&self, paths: &XdgPaths) -> ThumbnailConfig {
        ThumbnailConfig {
            cache_root: paths.thumbnails_dir.clone(),
            enabled: self.thumbnails_enabled,
            max_file_bytes: self.thumbnail_max_file_bytes,
            max_dimension: self.thumbnail_max_dimension,
            max_workers: self.thumbnail_max_workers.clamp(1, 4),
            target_size: 128,
        }
    }

    pub fn parsed_sort_column(&self) -> SortColumn {
        match self.sort_column.to_ascii_lowercase().as_str() {
            "size" => SortColumn::Size,
            "modified" | "date" => SortColumn::Modified,
            "kind" | "type" => SortColumn::Kind,
            _ => SortColumn::Name,
        }
    }

    pub fn parsed_sort_order(&self) -> SortOrder {
        match self.sort_order.to_ascii_lowercase().as_str() {
            "desc" | "descending" => SortOrder::Descending,
            _ => SortOrder::Ascending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bookmark {
    pub name: String,
    pub path: PathBuf,
}

/// The bookmarks. At the first start, those of Thunar and other GTK programs are taken over.
pub fn load_bookmarks(paths: &XdgPaths) -> Vec<Bookmark> {
    match std::fs::read_to_string(&paths.bookmarks_file) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        Err(_) => {
            let gtk = paths.config_dir.with_file_name("gtk-3.0").join("bookmarks");
            std::fs::read_to_string(gtk).map(|raw| parse_gtk_bookmarks(&raw)).unwrap_or_default()
        }
    }
}

/// Reads lines such as `file:///home/me/Some%20folder A name`. Remote addresses are left out.
fn parse_gtk_bookmarks(text: &str) -> Vec<Bookmark> {
    use std::os::unix::ffi::OsStringExt;
    let mut list: Vec<Bookmark> = Vec::new();
    for line in text.lines() {
        let (uri, name) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let Some(encoded) = uri.strip_prefix("file://").filter(|p| p.starts_with('/')) else { continue };
        let bytes: Vec<u8> = percent_encoding::percent_decode_str(encoded).collect();
        let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        let name = if name.is_empty() { crate::fs::util::display_name(&path) } else { name.to_string() };
        if !list.iter().any(|b| b.path == path) {
            list.push(Bookmark { name, path });
        }
    }
    list
}

pub fn save_bookmarks(paths: &XdgPaths, bookmarks: &[Bookmark]) -> Result<()> {
    let raw = serde_json::to_string_pretty(bookmarks)
        .map_err(|e| ThunderError::Config(e.to_string()))?;
    atomic_write(&paths.bookmarks_file, raw.as_bytes())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    pub left_tabs: Vec<PathBuf>,
    pub left_active_tab: usize,
    pub right_tabs: Vec<PathBuf>,
    pub right_active_tab: usize,
    pub dual_pane_open: bool,
    pub sidebar_visible: bool,
    pub sidebar_mode: String,
    pub view_mode: String,
    pub sort_column: String,
    pub sort_order: String,
    pub show_hidden: bool,
    pub vim_mode: bool,
    pub window_opacity: f64,
    #[serde(alias = "glass_theme")]
    pub theme: String,
    /// "thunder" for the program's own pictures of files, "system" for those of the icon theme.
    pub icons: String,
    pub accent_color: String,
    pub corner_radius: u32,
    pub font_size: u32,
    pub alternating_rows: bool,
    pub default_folder_color: String,
    pub compact_rows: bool,
    pub preview_visible: bool,
    pub sidebar_width: i32,
    pub window_width: i32,
    pub window_height: i32,
    pub maximized: bool,
    /// Zoom levels in pixels; 0 stands for the size in thunder.toml.
    pub icon_size_list: i32,
    pub icon_size_grid: i32,
    /// Columns of the list view the user turned off.
    pub hidden_columns: Vec<String>,
    /// Files the user put aside to copy or move them later.
    pub shelf: Vec<PathBuf>,
}

impl Default for SessionState {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        Self {
            left_tabs: vec![home.clone()],
            left_active_tab: 0,
            right_tabs: vec![home],
            right_active_tab: 0,
            dual_pane_open: false,
            sidebar_visible: true,
            sidebar_mode: "places".into(),
            view_mode: "list".into(),
            sort_column: "name".into(),
            sort_order: "asc".into(),
            show_hidden: false,
            vim_mode: false,
            window_opacity: 1.0,
            theme: DEFAULT_THEME.into(),
            icons: "thunder".into(),
            accent_color: "default".into(),
            corner_radius: DEFAULT_RADIUS,
            font_size: 13,
            alternating_rows: false,
            default_folder_color: "system".into(),
            compact_rows: false,
            preview_visible: false,
            sidebar_width: 240,
            window_width: 1280,
            window_height: 780,
            maximized: false,
            icon_size_list: 0,
            icon_size_grid: 0,
            hidden_columns: vec!["permissions".into()],
            shelf: Vec::new(),
        }
    }
}

impl SessionState {
    pub fn load_or_default(paths: &XdgPaths, cfg: &AppConfig) -> Self {
        let stored = std::fs::read_to_string(&paths.session_file)
            .ok()
            .and_then(|raw| serde_json::from_str::<SessionState>(&raw).ok());
        let mut session = stored.unwrap_or_else(|| {
            let mut s = Self::default();
            s.apply_config_defaults(cfg);
            s
        });
        session.sanitize();
        if session.icon_size_list == 0 {
            session.icon_size_list = cfg.icon_size_list;
        }
        if session.icon_size_grid == 0 {
            session.icon_size_grid = cfg.icon_size_grid;
        }
        session
    }

    /// Brings values from hand-edited or older files back into the range the window can use.
    pub fn sanitize(&mut self) {
        replace_old_theme(&mut self.theme, &mut self.window_opacity, &mut self.corner_radius, &mut self.alternating_rows);
        self.shelf.retain(|p| p.is_absolute());
        self.window_opacity = if self.window_opacity.is_finite() { self.window_opacity.clamp(0.45, 1.0) } else { 1.0 };
        self.corner_radius = self.corner_radius.min(14);
        self.font_size = self.font_size.clamp(11, 16);
        self.sidebar_width = self.sidebar_width.clamp(160, 480);
        self.window_width = self.window_width.clamp(480, 16_384);
        self.window_height = self.window_height.clamp(320, 16_384);
        for size in [&mut self.icon_size_list, &mut self.icon_size_grid] {
            *size = if *size > 0 { (*size).clamp(16, 256) } else { 0 };
        }
        for (tabs, active) in [
            (&mut self.left_tabs, &mut self.left_active_tab),
            (&mut self.right_tabs, &mut self.right_active_tab),
        ] {
            tabs.retain(|t| t.is_absolute() || t.as_os_str() == TRASH_URI);
            if tabs.is_empty() {
                tabs.push(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")));
            }
            *active = (*active).min(tabs.len() - 1);
        }
    }

    fn apply_config_defaults(&mut self, cfg: &AppConfig) {
        self.dual_pane_open = cfg.dual_pane_default;
        self.sidebar_visible = cfg.sidebar_visible;
        self.sidebar_mode = cfg.sidebar_mode.clone();
        self.view_mode = cfg.view_mode.clone();
        self.sort_column = cfg.sort_column.clone();
        self.sort_order = cfg.sort_order.clone();
        self.show_hidden = cfg.show_hidden;
        self.vim_mode = cfg.vim_mode;
        self.window_opacity = cfg.window_opacity.clamp(0.45, 1.0);
        self.theme = cfg.theme.clone();
        self.icons = cfg.icons.clone();
        self.accent_color = cfg.accent_color.clone();
        self.corner_radius = cfg.corner_radius.clamp(0, 14);
        self.font_size = cfg.font_size.clamp(11, 16);
        self.alternating_rows = cfg.alternating_rows;
        self.default_folder_color = cfg.default_folder_color.clone();
        self.compact_rows = cfg.compact_rows;
        self.preview_visible = cfg.preview_visible;
        self.sidebar_width = cfg.sidebar_width.clamp(160, 480);
        self.window_width = cfg.window_width;
        self.window_height = cfg.window_height;
    }

    pub fn save(&self, paths: &XdgPaths) -> Result<()> {
        let raw =
            serde_json::to_string_pretty(self).map_err(|e| ThunderError::Config(e.to_string()))?;
        atomic_write(&paths.session_file, raw.as_bytes())
    }

    pub async fn save_async(&self, paths: &XdgPaths) -> Result<()> {
        let (this, paths) = (self.clone(), paths.clone());
        tokio::task::spawn_blocking(move || this.save(&paths))
            .await
            .map_err(|e| ThunderError::Config(e.to_string()))?
    }
}

/// Replaces a file so that a crash leaves either the old or the new content, never a part of it.
/// Keeps the file's permissions, and writes through symlinks (as used to manage dotfiles).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ThunderError::from_io(parent, e))?;
    }
    let mode = std::fs::metadata(&target).map_or(0o600, |m| m.permissions().mode() & 0o777);
    let mut name = target.file_name().unwrap_or_default().to_owned();
    name.push(format!(".tmp.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let tmp = target.with_file_name(name);

    let write = || {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        ThunderError::from_io(path, e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bookmarks_of_other_programs_are_understood() {
        let text = "file:///home/me/Some%20folder\nfile:///srv/data Work files\nsftp://host/x\n\nfile:///srv/data\n";
        let list = parse_gtk_bookmarks(text);
        let found: Vec<_> = list.iter().map(|b| (b.name.as_str(), b.path.to_str().unwrap())).collect();
        assert_eq!(found, [("Some folder", "/home/me/Some folder"), ("Work files", "/srv/data")]);
    }

    #[test]
    fn atomic_write_keeps_links_and_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("dotfiles/thunder.toml");
        let link = tmp.path().join("thunder.toml");
        atomic_write(&real, b"one").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        atomic_write(&link, b"two").unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&real).unwrap(), b"two");
        assert_eq!(real.metadata().unwrap().permissions().mode() & 0o777, 0o640);

        std::thread::scope(|s| {
            for i in 0..8u8 {
                let real = &real;
                s.spawn(move || atomic_write(real, &[b'0' + i; 5000]).unwrap());
            }
        });
        let end = std::fs::read(&real).unwrap();
        assert!(end.len() == 5000 && end.iter().all(|b| *b == end[0]));
        assert_eq!(real.parent().unwrap().read_dir().unwrap().count(), 1, "no temporary files left");
    }

    #[test]
    fn a_broken_config_is_reported_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut paths = XdgPaths::resolve();
        paths.config_file = tmp.path().join("thunder.toml");
        std::fs::write(&paths.config_file, "icon_size_list = [").unwrap();
        let (cfg, problem) = AppConfig::load(&paths);
        assert!(problem.is_some());
        assert_eq!(cfg.icon_size_list, 24);
        assert_eq!(std::fs::read_to_string(&paths.config_file).unwrap(), "icon_size_list = [");
    }

    #[test]
    fn themes_of_earlier_versions_are_replaced() {
        let old = |theme: &str| {
            let raw = format!(r#"{{"glass_theme":"{theme}","window_opacity":0.7,"corner_radius":9,"alternating_rows":true}}"#);
            let mut s: SessionState = serde_json::from_str(&raw).unwrap();
            s.sanitize();
            (s.theme, s.window_opacity, s.corner_radius, s.alternating_rows)
        };
        assert_eq!(old("tahoe"), ("storm".into(), 1.0, DEFAULT_RADIUS, false));
        assert_eq!(old("native"), ("system".into(), 0.7, 9, true));
        assert_eq!(old("daylight"), ("daylight".into(), 0.7, 9, true));
    }

    #[test]
    fn session_values_are_brought_into_range() {
        let raw = r#"{"left_tabs":[],"left_active_tab":9,"right_tabs":["/a","rel"],"right_active_tab":4,
                      "window_opacity":0.0,"font_size":400,"window_width":-5}"#;
        let mut s: SessionState = serde_json::from_str(raw).unwrap();
        s.sanitize();
        assert_eq!((s.left_tabs.len(), s.left_active_tab), (1, 0));
        assert_eq!((s.right_tabs.len(), s.right_active_tab), (1, 0));
        assert!(s.window_opacity >= 0.45 && s.font_size == 16 && s.window_width >= 480);
    }
}
