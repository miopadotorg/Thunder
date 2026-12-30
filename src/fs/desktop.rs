// src/fs/desktop.rs — Installed applications: listing, launching and defaults, through GIO
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gtk4::prelude::*;
use gtk4::{gio, glib};

use crate::error::{Result, ThunderError};

#[derive(Debug, Clone)]
pub struct DesktopApp {
    pub desktop_id: String,
    pub name: String,
    pub icon: Option<String>,
    pub is_default: bool,
    /// Whether the application says it can open the requested type.
    pub recommended: bool,
}

/// Application data folders, the user's first.
pub fn data_dirs() -> Vec<PathBuf> {
    std::iter::once(glib::user_data_dir()).chain(glib::system_data_dirs()).collect()
}

/// Lists installed applications: the default for `mime_filter`, others that support it, the rest.
pub async fn list_desktop_apps(mime_filter: Option<String>) -> Vec<DesktopApp> {
    tokio::task::spawn_blocking(move || list_desktop_apps_sync(mime_filter.as_deref()))
        .await
        .unwrap_or_default()
}

pub fn list_desktop_apps_sync(mime_filter: Option<&str>) -> Vec<DesktopApp> {
    let id_of = |a: &gio::AppInfo| a.id().map(String::from);
    let default = mime_filter.and_then(|m| gio::AppInfo::default_for_type(m, false)).and_then(|a| id_of(&a));
    let fitting: HashSet<String> = mime_filter
        .map(|m| gio::AppInfo::all_for_type(m).iter().filter_map(id_of).collect())
        .unwrap_or_default();

    let mut list: Vec<DesktopApp> = gio::AppInfo::all()
        .into_iter()
        .filter_map(|app| {
            let desktop_id = id_of(&app)?;
            let is_default = default.as_ref() == Some(&desktop_id);
            let recommended = is_default || fitting.contains(&desktop_id);
            // Applications that cannot take files are of no use here.
            let usable = app.should_show() && (recommended || app.supports_files() || app.supports_uris());
            (is_default || usable).then(|| DesktopApp {
                name: app.display_name().into(),
                icon: app.icon().and_then(|i| IconExt::to_string(&i)).map(Into::into),
                desktop_id,
                is_default,
                recommended,
            })
        })
        .collect();
    list.sort_by(|a, b| {
        (b.is_default, b.recommended)
            .cmp(&(a.is_default, a.recommended))
            .then_with(|| crate::fs::natural_cmp(&a.name, &b.name))
    });
    list
}

pub fn find_app(desktop_id: &str) -> Option<gio::AppInfo> {
    gio::AppInfo::all().into_iter().find(|a| a.id().as_deref() == Some(desktop_id))
}

pub fn default_app(mime: &str) -> Option<gio::AppInfo> {
    gio::AppInfo::default_for_type(mime, false)
}

/// Starts `app` with `files`. Must run on the main thread when a launch context is given.
pub fn launch(app: &gio::AppInfo, files: &[PathBuf], ctx: Option<&gio::AppLaunchContext>) -> Result<()> {
    let files: Vec<gio::File> = files.iter().map(gio::File::for_path).collect();
    app.launch(&files, ctx)
        .map_err(|e| ThunderError::Op(format!("Could not start {}: {}", app.display_name(), e.message())))
}

/// Makes an application the default for a MIME type.
pub fn set_default_app_for_mime(desktop_id: &str, mime_type: &str) -> Result<()> {
    let app = find_app(desktop_id)
        .ok_or_else(|| ThunderError::Op(format!("{desktop_id} is no longer installed")))?;
    app.set_as_default_for_type(mime_type)
        .map_err(|e| ThunderError::Op(format!("Could not change the default application: {}", e.message())))
}

/// Whether `path` is a program the user may start by opening it.
pub fn is_launcher(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "desktop")
}
