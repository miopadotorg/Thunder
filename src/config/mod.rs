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

    pub thumbnails_enabled: bool,
    pub thumbnail_max_file_bytes: u64,
    pub thumbnail_max_dimension: u32,
    pub thumbnail_max_workers: usize,

    pub remote_timeout_ms: u64,

    pub terminal_shell: String,
    pub terminal_font_size: u32,

    pub window_opacity: f64,
    pub glass_theme: String,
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
            thumbnails_enabled: true,
            thumbnail_max_file_bytes: 33_554_432,
            thumbnail_max_dimension: 8192,
            thumbnail_max_workers: 2,
            remote_timeout_ms: 2500,
            terminal_shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into()),
            terminal_font_size: 11,
            window_opacity: 0.86,
            glass_theme: "tahoe".into(),
            accent_color: "default".into(),
            corner_radius: 8,
            font_size: 13,
            alternating_rows: true,
            default_folder_color: "system".into(),
            compact_rows: false,
            preview_visible: false,
            sidebar_width: 240,
            window_width: 1280,
            window_height: 780,
        }
    }
}

impl AppConfig {
    pub fn load_or_default(paths: &XdgPaths) -> Self {
        match std::fs::read_to_string(&paths.config_file) {
            Ok(raw) => toml::from_str(&raw).unwrap_or_default(),
            Err(_) => {
                let _ = atomic_write(&paths.config_file, DEFAULT_CONFIG_TOML.as_bytes());
                Self::default()
            }
        }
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

pub fn load_bookmarks(paths: &XdgPaths) -> Vec<Bookmark> {
    std::fs::read_to_string(&paths.bookmarks_file)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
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
    pub glass_theme: String,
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
            window_opacity: 0.86,
            glass_theme: "tahoe".into(),
            accent_color: "default".into(),
            corner_radius: 8,
            font_size: 13,
            alternating_rows: true,
            default_folder_color: "system".into(),
            compact_rows: false,
            preview_visible: false,
            sidebar_width: 240,
            window_width: 1280,
            window_height: 780,
        }
    }
}

impl SessionState {
    pub fn load_or_default(paths: &XdgPaths, cfg: &AppConfig) -> Self {
        match std::fs::read_to_string(&paths.session_file) {
            Ok(raw) => serde_json::from_str::<SessionState>(&raw).unwrap_or_else(|_| {
                let mut s = Self::default();
                s.apply_config_defaults(cfg);
                s
            }),
            Err(_) => {
                let mut s = Self::default();
                s.apply_config_defaults(cfg);
                s
            }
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
        self.glass_theme = cfg.glass_theme.clone();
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

    pub async fn save_async(&self, paths: &XdgPaths) -> Result<()> {
        let raw =
            serde_json::to_string_pretty(self).map_err(|e| ThunderError::Config(e.to_string()))?;
        let target = paths.session_file.clone();
        tokio::task::spawn_blocking(move || atomic_write(&target, raw.as_bytes()))
            .await
            .map_err(|e| ThunderError::Config(e.to_string()))?
    }
}

/// Atomic file write: write to sibling `.tmp` file, sync, then rename into place.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ThunderError::from_io(parent, e))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, data).map_err(|e| ThunderError::from_io(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        ThunderError::from_io(path, e)
    })
}
