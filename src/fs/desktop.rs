// src/fs/desktop.rs — Freedesktop .desktop scanner for "Open With…" & xdg-mime default setter
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::{Result, ThunderError};

#[derive(Debug, Clone)]
pub struct DesktopApp {
    pub desktop_id: String,
    pub name: String,
    pub exec: String,
    pub icon: String,
    pub mime_types: Vec<String>,
}

/// Scans standard XDG application directories for installed GUI apps off-thread.
pub async fn list_desktop_apps(mime_filter: Option<String>) -> Vec<DesktopApp> {
    tokio::task::spawn_blocking(move || list_desktop_apps_sync(mime_filter.as_deref()))
        .await
        .unwrap_or_default()
}

pub fn list_desktop_apps_sync(mime_filter: Option<&str>) -> Vec<DesktopApp> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
    ];
    if let Some(data) = dirs::data_local_dir() {
        dirs.push(data.join("flatpak/exports/share/applications"));
        dirs.push(data.join("applications"));
    }

    let mut apps: HashMap<String, DesktopApp> = HashMap::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let desktop_id = entry.file_name().to_string_lossy().into_owned();
            if let Some(app) = parse_desktop_file(&path, &desktop_id) {
                apps.insert(desktop_id, app);
            }
        }
    }

    let mut list: Vec<DesktopApp> = apps.into_values().collect();
    list.sort_by(|a, b| {
        let am = mime_filter
            .map(|m| a.mime_types.iter().any(|t| t == m))
            .unwrap_or(false);
        let bm = mime_filter
            .map(|m| b.mime_types.iter().any(|t| t == m))
            .unwrap_or(false);
        bm.cmp(&am)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    list
}

fn parse_desktop_file(path: &Path, desktop_id: &str) -> Option<DesktopApp> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = None;
    let mut exec = None;
    let mut icon = String::new();
    let mut mime_types = Vec::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut is_app = true;

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Name" if name.is_none() => name = Some(val.to_string()),
            "Exec" => exec = Some(val.to_string()),
            "Icon" => icon = val.to_string(),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "Type" => is_app = val == "Application",
            "MimeType" => {
                mime_types = val
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
            }
            _ => {}
        }
    }

    if !is_app || no_display || hidden {
        return None;
    }
    Some(DesktopApp {
        desktop_id: desktop_id.to_string(),
        name: name?,
        exec: exec?,
        icon,
        mime_types,
    })
}

/// Launches `file_path` with the chosen `.desktop` application, stripping Freedesktop field codes.
pub async fn launch_desktop_app(app: &DesktopApp, file_path: &Path) -> Result<()> {
    let mut args: Vec<String> = shlex::split(&app.exec)
        .unwrap_or_else(|| app.exec.split_whitespace().map(String::from).collect());
    if args.is_empty() {
        return Err(ThunderError::Config("Empty Exec= command".into()));
    }
    let bin = args.remove(0);
    let mut replaced = false;
    let mut final_args = Vec::new();
    let file_str = file_path.to_string_lossy().into_owned();
    let file_uri = crate::fs::thumbnail::file_uri_for(file_path);

    for arg in args {
        match arg.as_str() {
            "%f" | "%F" => {
                final_args.push(file_str.clone());
                replaced = true;
            }
            "%u" | "%U" => {
                final_args.push(file_uri.clone());
                replaced = true;
            }
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            _ => final_args.push(arg),
        }
    }
    if !replaced {
        final_args.push(file_str);
    }

    tokio::process::Command::new(&bin)
        .args(&final_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| ThunderError::from_io(bin, e))?;
    Ok(())
}

/// Sets the default Freedesktop handler for `mime_type` using `xdg-mime default`.
pub async fn set_default_app_for_mime(desktop_id: &str, mime_type: &str) -> Result<()> {
    let st = tokio::process::Command::new("xdg-mime")
        .args(["default", desktop_id, mime_type])
        .status()
        .await
        .map_err(|e| ThunderError::from_io("xdg-mime", e))?;
    if st.success() {
        Ok(())
    } else {
        Err(ThunderError::Config(format!(
            "xdg-mime default failed for {mime_type}"
        )))
    }
}
