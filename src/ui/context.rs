// src/ui/context.rs — State shared by all windows: configuration, appearance, bookmarks, caches
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, CssProvider};

use crate::config::actions::CustomAction;
use crate::config::folder_colors::FolderColorStore;
use crate::config::{save_bookmarks, AppConfig, Bookmark, SessionState, XdgPaths};
use crate::fs::util::display_name;
use crate::fs::FileEntry;
use crate::runtime::RuntimeHub;
use crate::ui::clipboard::FileClipboard;
use crate::ui::devices::Devices;
use crate::ui::jobs::JobCenter;
use crate::ui::keys::KeyMap;
use crate::ui::thumbs::ThumbQueue;
use crate::ui::{build_theme_css, FolderIconCache, ThemeOptions};

/// Calls every handler until it says, by returning false, that its owner is gone.
pub struct Signal<T: 'static>(RefCell<Vec<Handler<T>>>);

type Handler<T> = Rc<dyn Fn(&T) -> bool>;

impl<T> Default for Signal<T> {
    fn default() -> Self {
        Self(RefCell::default())
    }
}

impl<T> Signal<T> {
    pub fn connect(&self, f: impl Fn(&T) -> bool + 'static) {
        self.0.borrow_mut().push(Rc::new(f));
    }

    pub fn emit(&self, value: &T) {
        let handlers = self.0.borrow().clone();
        for h in handlers {
            if !h(value) {
                self.0.borrow_mut().retain(|x| !Rc::ptr_eq(x, &h));
            }
        }
    }
}

/// Something every window may have to react to.
#[derive(Debug, Clone)]
pub enum AppEvent {
    FolderColors,
    Bookmarks,
    Actions,
    /// A disk or server was connected or removed.
    Devices,
    /// The set of files waiting to be moved by a paste.
    CutFiles,
    Jobs,
    /// Items were moved on disk, as `(from, to)`.
    Renamed(Vec<(PathBuf, PathBuf)>),
    DirDirty(PathBuf),
}

/// Colors, fonts and density, applied to all windows at once.
pub struct Look {
    theme: RefCell<ThemeOptions>,
    provider: CssProvider,
    terminal_font_pt: u32,
}

impl Look {
    fn new(theme: ThemeOptions, terminal_font_pt: u32) -> Self {
        let look = Self { theme: RefCell::new(theme), provider: CssProvider::new(), terminal_font_pt };
        look.apply();
        look
    }

    /// Must run after GTK has been initialized.
    pub fn install(&self) {
        if let Some(display) = gtk4::gdk::Display::default() {
            // Above the user's own gtk.css, so that the chosen theme is what is shown.
            gtk4::style_context_add_provider_for_display(
                &display,
                &self.provider,
                gtk4::STYLE_PROVIDER_PRIORITY_USER + 1,
            );
        }
        self.apply();
    }

    pub fn theme(&self) -> ThemeOptions {
        self.theme.borrow().clone()
    }

    pub fn update(&self, change: impl FnOnce(&mut ThemeOptions)) {
        change(&mut self.theme.borrow_mut());
        self.apply();
    }

    fn apply(&self) {
        let theme = self.theme.borrow();
        let terminal = format!(".thunder-terminal-view {{ font-size: {}pt; }}", self.terminal_font_pt);
        self.provider.load_from_string(&(build_theme_css(&theme) + &terminal));
        if let Some(settings) = gtk4::Settings::default() {
            // All built-in themes are dark. Widgets they do not style have to match.
            let dark = !theme.preset.eq_ignore_ascii_case("native");
            if dark {
                settings.set_gtk_application_prefer_dark_theme(true);
            } else {
                settings.reset_property("gtk-application-prefer-dark-theme");
            }
        }
    }
}

pub struct Shared {
    pub runtime: RuntimeHub,
    pub xdg: XdgPaths,
    pub cfg: AppConfig,
    pub session: RefCell<SessionState>,
    pub look: Look,
    pub actions: RefCell<Vec<CustomAction>>,
    pub bookmarks: RefCell<Vec<Bookmark>>,
    pub folder_colors: FolderColorStore,
    pub default_folder_color: RefCell<String>,
    pub icon_cache: FolderIconCache,
    pub keys: KeyMap,
    pub clipboard: FileClipboard,
    pub jobs: JobCenter,
    pub thumbs: ThumbQueue,
    pub devices: Devices,
    pub events: Signal<AppEvent>,
    /// Problems found while starting, shown by the first window.
    pub notices: RefCell<Vec<String>>,
    /// Private folders for files taken out of archives, removed when the program ends.
    temp_dirs: RefCell<Vec<PathBuf>>,
    special_icons: HashMap<PathBuf, &'static str>,
    type_icons: RefCell<HashMap<String, gio::Icon>>,
}

/// Cheap handle to the shared state.
#[derive(Clone)]
pub struct AppContext(Rc<Shared>);

impl std::ops::Deref for AppContext {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.0
    }
}

impl AppContext {
    pub fn new(runtime: RuntimeHub, xdg: XdgPaths, cfg: AppConfig, session: SessionState, mut notices: Vec<String>) -> Self {
        let actions = crate::config::actions::try_load_actions(&xdg).unwrap_or_else(|e| {
            notices.push(format!("actions.toml was ignored: {e}"));
            crate::config::actions::default_actions()
        });
        let theme = ThemeOptions {
            opacity: session.window_opacity,
            preset: session.glass_theme.clone(),
            accent: session.accent_color.clone(),
            corner_radius: session.corner_radius,
            font_size: session.font_size,
            compact_rows: session.compact_rows,
            alternating_rows: session.alternating_rows,
        };
        let (keys, key_problems) = KeyMap::new(&cfg.shortcuts);
        notices.extend(key_problems);
        Self(Rc::new(Shared {
            look: Look::new(theme, cfg.terminal_font_size),
            actions: RefCell::new(actions),
            bookmarks: RefCell::new(crate::config::load_bookmarks(&xdg)),
            folder_colors: FolderColorStore::load(xdg.folder_colors_file.clone()),
            default_folder_color: RefCell::new(session.default_folder_color.clone()),
            icon_cache: FolderIconCache::new(),
            keys,
            clipboard: FileClipboard::default(),
            jobs: JobCenter::default(),
            thumbs: ThumbQueue::new(runtime.clone()),
            devices: Devices::default(),
            events: Signal::default(),
            notices: RefCell::new(notices),
            temp_dirs: RefCell::default(),
            special_icons: special_folder_icons(),
            type_icons: RefCell::default(),
            session: RefCell::new(session),
            runtime,
            xdg,
            cfg,
        }))
    }

    /// Runs `f` where it may block, and gives back its result on the main thread.
    pub async fn blocking<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
        self.runtime.spawn_blocking(f).await.ok()
    }

    pub fn home_trash(&self) -> &Path {
        &self.xdg.trash_dir
    }

    pub fn trash_roots(&self) -> Vec<PathBuf> {
        let mounts: Vec<PathBuf> = self.runtime.mounts.snapshot().into_iter().map(|m| m.mount_point).collect();
        crate::fs::trash::all_trash_roots(&self.xdg.trash_dir, &mounts)
    }

    /// Makes a folder only this user can read.
    pub fn new_temp_dir(&self) -> crate::error::Result<PathBuf> {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let base = std::env::temp_dir();
        for _ in 0..1000 {
            let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = base.join(format!("thunder-fm-{}-{n}", std::process::id()));
            if dir.symlink_metadata().is_err() {
                crate::fs::util::create_private_dir(&dir)?;
                self.temp_dirs.borrow_mut().push(dir.clone());
                return Ok(dir);
            }
        }
        Err(crate::error::ThunderError::AlreadyExists(base))
    }

    pub fn remove_temp_dirs(&self) {
        for dir in self.temp_dirs.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // -- Icons ----------------------------------------------------------------------------------

    pub fn folder_texture(&self, path: &Path, px: u32) -> Option<gtk4::gdk::MemoryTexture> {
        let swatch = self.folder_colors.effective_swatch(path, &self.default_folder_color.borrow())?;
        // A few fixed sizes keep the cache small.
        let size = [32, 48, 64, 128, 256, 512].into_iter().find(|s| *s >= px).unwrap_or(512);
        Some(self.icon_cache.get_or_render(swatch, size))
    }

    /// Icon for an entry that has no thumbnail and no folder color.
    pub fn icon_for(&self, entry: &FileEntry) -> gio::Icon {
        if entry.is_dir {
            if let Some(name) = self.special_icons.get(&entry.path) {
                return gio::ThemedIcon::from_names(&[name, "folder"]).upcast();
            }
        }
        let key = if entry.is_dir || entry.icon_name == "application-x-executable" || entry.icon_name == "dialog-warning" {
            &entry.icon_name
        } else {
            &entry.mime
        };
        if let Some(icon) = self.type_icons.borrow().get(key) {
            return icon.clone();
        }
        let icon = if key == &entry.mime {
            let icon = gio::content_type_get_icon(&entry.mime);
            if let Some(themed) = icon.downcast_ref::<gio::ThemedIcon>() {
                themed.append_name(&entry.icon_name);
                themed.append_name("text-x-generic");
            }
            icon
        } else {
            gio::ThemedIcon::new(&entry.icon_name).upcast()
        };
        self.type_icons.borrow_mut().insert(key.clone(), icon.clone());
        icon
    }

    /// Shows a folder's color, or else its themed icon.
    pub fn set_folder_icon(&self, image: &gtk4::Image, path: &Path, px: u32) {
        match self.folder_texture(path, px) {
            Some(tex) => image.set_paintable(Some(&tex)),
            None => image.set_icon_name(Some(self.special_icons.get(path).copied().unwrap_or("folder"))),
        }
    }

    pub fn set_folder_color(&self, paths: &[PathBuf], color: Option<&str>) {
        self.folder_colors.set_many(paths, color, &self.runtime);
        self.events.emit(&AppEvent::FolderColors);
    }

    /// Changes the appearance of all windows and remembers it.
    pub fn change_look(&self, change: impl FnOnce(&mut ThemeOptions)) {
        self.look.update(change);
        let t = self.look.theme();
        let mut s = self.session.borrow_mut();
        s.window_opacity = t.opacity;
        s.glass_theme = t.preset;
        s.accent_color = t.accent;
        s.corner_radius = t.corner_radius;
        s.font_size = t.font_size;
        s.compact_rows = t.compact_rows;
        s.alternating_rows = t.alternating_rows;
    }

    /// The color of folders that have none of their own; "system" for the icon theme's folder.
    pub fn set_default_folder_color(&self, id: &str) {
        self.default_folder_color.replace(id.to_string());
        self.session.borrow_mut().default_folder_color = id.to_string();
        self.events.emit(&AppEvent::FolderColors);
    }

    // -- Bookmarks ------------------------------------------------------------------------------

    pub fn edit_bookmarks(&self, change: impl FnOnce(&mut Vec<Bookmark>)) {
        change(&mut self.bookmarks.borrow_mut());
        if let Err(e) = save_bookmarks(&self.xdg, &self.bookmarks.borrow()) {
            self.jobs.toast(&format!("Could not save the bookmarks: {e}"));
        }
        self.events.emit(&AppEvent::Bookmarks);
    }

    /// Returns false if the folder is already bookmarked.
    pub fn add_bookmark(&self, path: &Path) -> bool {
        if self.bookmarks.borrow().iter().any(|b| b.path == path) {
            return false;
        }
        self.edit_bookmarks(|list| list.push(Bookmark { name: display_name(path), path: path.to_path_buf() }));
        true
    }

    /// Lets folder colors, bookmarks and open tabs follow items that were renamed or moved.
    pub fn items_renamed(&self, pairs: Vec<(PathBuf, PathBuf)>) {
        if pairs.is_empty() {
            return;
        }
        self.folder_colors.renamed(&pairs, &self.runtime);
        let moved = |p: &Path| {
            pairs.iter().find_map(|(from, to)| {
                let rest = p.strip_prefix(from).ok()?;
                Some(if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) })
            })
        };
        if self.bookmarks.borrow().iter().any(|b| moved(&b.path).is_some()) {
            self.edit_bookmarks(|list| {
                for b in list {
                    if let Some(new) = moved(&b.path) {
                        if b.name == display_name(&b.path) {
                            b.name = display_name(&new);
                        }
                        b.path = new;
                    }
                }
            });
        }
        self.events.emit(&AppEvent::Renamed(pairs));
    }
}

/// The user's standard folders and the icons themes have for them.
pub fn special_folders() -> Vec<(&'static str, &'static str, PathBuf)> {
    let home = dirs::home_dir();
    let list = [
        ("Desktop", "user-desktop", dirs::desktop_dir()),
        ("Documents", "folder-documents", dirs::document_dir()),
        ("Downloads", "folder-download", dirs::download_dir()),
        ("Music", "folder-music", dirs::audio_dir()),
        ("Pictures", "folder-pictures", dirs::picture_dir()),
        ("Videos", "folder-videos", dirs::video_dir()),
        ("Templates", "folder-templates", dirs::template_dir()),
        ("Public", "folder-publicshare", dirs::public_dir()),
    ];
    list.into_iter()
        // A folder that is turned off in user-dirs.dirs points at the home folder itself.
        .filter_map(|(label, icon, dir)| dir.filter(|d| Some(d) != home.as_ref()).map(|d| (label, icon, d)))
        .collect()
}

fn special_folder_icons() -> HashMap<PathBuf, &'static str> {
    let mut map: HashMap<_, _> = special_folders().into_iter().map(|(_, icon, dir)| (dir, icon)).collect();
    if let Some(h) = dirs::home_dir() {
        map.insert(h, "user-home");
    }
    map
}
