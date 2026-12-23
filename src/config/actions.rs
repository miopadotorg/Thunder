// src/config/actions.rs — Custom Actions engine with TOML schema & Thunar uca.xml import
use std::path::Path;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use shlex::try_quote;

use crate::config::{atomic_write, XdgPaths, DEFAULT_ACTIONS_TOML};
use crate::error::{Result, ThunderError};
use crate::fs::{FileEntry, FileKind};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionsFile {
    #[serde(default)]
    pub actions: Vec<CustomAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomAction {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default = "default_patterns")]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub mime_prefixes: Vec<String>,
    #[serde(default = "default_true")]
    pub for_directories: bool,
    #[serde(default = "default_true")]
    pub for_files: bool,
    #[serde(default = "default_true")]
    pub multiple_selection: bool,
    #[serde(default)]
    pub shortcut: Option<String>,
}

fn default_icon() -> String {
    "system-run".into()
}

fn default_patterns() -> Vec<String> {
    vec!["*".into()]
}

fn default_true() -> bool {
    true
}

impl CustomAction {
    /// Returns true if this custom action applies to the current selection.
    pub fn matches_selection(&self, entries: &[FileEntry]) -> bool {
        if entries.is_empty() {
            // Directory-background actions require for_directories.
            return self.for_directories;
        }
        if entries.len() > 1 && !self.multiple_selection {
            return false;
        }
        for entry in entries {
            let is_dir = matches!(entry.kind, FileKind::Directory);
            if is_dir && !self.for_directories {
                return false;
            }
            if !is_dir && !self.for_files {
                return false;
            }
            let pattern_ok = self.patterns.is_empty()
                || self.patterns.iter().any(|p| glob_match(p, &entry.name));
            if !pattern_ok {
                return false;
            }
            if !self.mime_prefixes.is_empty() && !is_dir {
                let mime_ok = self
                    .mime_prefixes
                    .iter()
                    .any(|prefix| entry.mime.starts_with(prefix));
                if !mime_ok {
                    return false;
                }
            }
        }
        true
    }

    /// Expands `%f`, `%F`, `%n`, `%N`, `%d`, `%D` with safe POSIX shell quoting.
    /// Rejects NUL bytes via `shlex::try_quote`.
    pub fn expand_command(&self, current_dir: &Path, selected: &[FileEntry]) -> Result<String> {
        let dir_str = current_dir.to_string_lossy();
        let q_dir = quote(&dir_str)?;

        let first_path = selected
            .first()
            .map(|e| e.path.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir_str.clone().into_owned());
        let first_name = selected
            .first()
            .map(|e| e.name.clone())
            .unwrap_or_else(|| {
                current_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".into())
            });
        let first_parent = selected
            .first()
            .and_then(|e| e.path.parent())
            .unwrap_or(current_dir)
            .to_string_lossy()
            .into_owned();

        let q_first_path = quote(&first_path)?;
        let q_first_name = quote(&first_name)?;
        let q_first_parent = quote(&first_parent)?;

        let all_paths = if selected.is_empty() {
            q_dir.clone()
        } else {
            let mut buf = Vec::with_capacity(selected.len());
            for e in selected {
                buf.push(quote(&e.path.to_string_lossy())?);
            }
            buf.join(" ")
        };

        let all_names = if selected.is_empty() {
            q_first_name.clone()
        } else {
            let mut buf = Vec::with_capacity(selected.len());
            for e in selected {
                buf.push(quote(&e.name)?);
            }
            buf.join(" ")
        };

        let mut out = String::with_capacity(self.command.len() + all_paths.len());
        let mut chars = self.command.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('f') => out.push_str(&q_first_path),
                    Some('F') => out.push_str(&all_paths),
                    Some('n') => out.push_str(&q_first_name),
                    Some('N') => out.push_str(&all_names),
                    Some('d') => out.push_str(&q_dir),
                    Some('D') => out.push_str(&q_first_parent),
                    Some('%') => out.push('%'),
                    Some(other) => {
                        out.push('%');
                        out.push(other);
                    }
                    None => out.push('%'),
                }
            } else {
                out.push(c);
            }
        }

        Ok(out)
    }
}

fn quote(s: &str) -> Result<String> {
    try_quote(s)
        .map(|cow| cow.into_owned())
        .map_err(|e| ThunderError::ShellQuote(e.to_string()))
}

/// Case-insensitive glob matcher supporting `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn load_actions(paths: &XdgPaths) -> Vec<CustomAction> {
    match std::fs::read_to_string(&paths.actions_file) {
        Ok(raw) => toml::from_str::<ActionsFile>(&raw)
            .map(|f| f.actions)
            .unwrap_or_else(|_| default_actions()),
        Err(_) => {
            let _ = atomic_write(&paths.actions_file, DEFAULT_ACTIONS_TOML.as_bytes());
            default_actions()
        }
    }
}

pub fn save_actions(paths: &XdgPaths, actions: &[CustomAction]) -> Result<()> {
    let file = ActionsFile {
        actions: actions.to_vec(),
    };
    let raw = toml::to_string_pretty(&file).map_err(|e| ThunderError::Config(e.to_string()))?;
    atomic_write(&paths.actions_file, raw.as_bytes())
}

pub fn default_actions() -> Vec<CustomAction> {
    toml::from_str::<ActionsFile>(DEFAULT_ACTIONS_TOML)
        .map(|f| f.actions)
        .unwrap_or_default()
}

/// Spawns a custom action detached on the background Tokio runtime.
pub async fn spawn_action(
    action: &CustomAction,
    current_dir: &Path,
    selected: &[FileEntry],
) -> Result<()> {
    let expanded = action.expand_command(current_dir, selected)?;
    tokio::process::Command::new("sh")
        .arg("-c")
        .arg(expanded)
        .current_dir(current_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| ThunderError::from_io("sh", e))?;
    Ok(())
}

/// Imports Xfce Thunar's `uca.xml` custom actions into Thunder's `CustomAction` format.
pub fn import_thunar_uca_xml(xml: &str) -> Result<Vec<CustomAction>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut actions = Vec::new();
    let mut in_action = false;
    let mut current_tag = String::new();

    let mut id = String::new();
    let mut name = String::new();
    let mut command = String::new();
    let mut description = String::new();
    let mut icon = String::new();
    let mut patterns = Vec::new();
    let mut mime_prefixes = Vec::new();
    let mut for_directories = false;
    let mut for_files = false;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = e.name().as_ref().to_string();
                if tag == "action" {
                    in_action = true;
                    id.clear();
                    name.clear();
                    command.clear();
                    description.clear();
                    icon.clear();
                    patterns.clear();
                    mime_prefixes.clear();
                    for_directories = false;
                    for_files = false;
                } else if in_action {
                    current_tag = tag;
                }
            }
            Ok(Event::Empty(e)) if in_action => {
                match e.name().as_ref() {
                    "directories" => for_directories = true,
                    "other-files" => for_files = true,
                    "text-files" => {
                        for_files = true;
                        mime_prefixes.push("text/".into());
                    }
                    "image-files" => {
                        for_files = true;
                        mime_prefixes.push("image/".into());
                    }
                    "audio-files" => {
                        for_files = true;
                        mime_prefixes.push("audio/".into());
                    }
                    "video-files" => {
                        for_files = true;
                        mime_prefixes.push("video/".into());
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_action => {
                let text = e.as_ref().to_string();
                match current_tag.as_str() {
                    "unique-id" => id = text,
                    "name" => name = text,
                    "command" => command = text,
                    "description" => description = text,
                    "icon" => icon = text,
                    "patterns" => {
                        patterns = text
                            .split(';')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect();
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let tag = e.name().as_ref().to_string();
                if tag == "action" && in_action {
                    in_action = false;
                    if !name.is_empty() && !command.is_empty() {
                        if id.is_empty() {
                            id = name
                                .to_lowercase()
                                .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
                        }
                        if patterns.is_empty() {
                            patterns.push("*".into());
                        }
                        if !for_directories && !for_files {
                            for_files = true;
                        }
                        actions.push(CustomAction {
                            id: id.clone(),
                            name: name.clone(),
                            description: description.clone(),
                            command: command.clone(),
                            icon: if icon.is_empty() {
                                "system-run".into()
                            } else {
                                icon.clone()
                            },
                            patterns: patterns.clone(),
                            mime_prefixes: mime_prefixes.clone(),
                            for_directories,
                            for_files,
                            multiple_selection: true,
                            shortcut: None,
                        });
                    }
                } else {
                    current_tag.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(ThunderError::Config(format!("Invalid uca.xml: {err}"))),
            _ => {}
        }
        buf.clear();
    }

    Ok(actions)
}
