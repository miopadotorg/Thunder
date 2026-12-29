// src/config/actions.rs — Custom Actions engine with TOML schema & Thunar uca.xml import
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Stdio;

use gtk4::prelude::FileExt as _;
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};

use crate::config::{atomic_write, XdgPaths, DEFAULT_ACTIONS_TOML};
use crate::error::{Result, ThunderError};
use crate::fs::FileEntry;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionsFile {
    #[serde(default)]
    pub actions: Vec<CustomAction>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
            let is_dir = entry.is_dir;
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
                if !self.matches_mime(&entry.mime) {
                    return false;
                }
            }
        }
        true
    }

    /// `image/` includes a type, `!image/` excludes it. Excluded types alone allow all others.
    fn matches_mime(&self, mime: &str) -> bool {
        let (mut included, mut any_include) = (false, false);
        for prefix in &self.mime_prefixes {
            match prefix.strip_prefix('!') {
                Some(excluded) if mime.starts_with(excluded) => return false,
                Some(_) => {}
                None => {
                    any_include = true;
                    // `text/` stands for everything readable as text, such as scripts and JSON.
                    included |= mime.starts_with(prefix)
                        || (prefix == "text/" && crate::fs::mime::is_text_type(mime));
                }
            }
        }
        included || !any_include
    }

    /// Expands `%f %F %u %U %n %N %d %D` with safe POSIX shell quoting.
    pub fn expand_command(&self, current_dir: &Path, selected: &[FileEntry]) -> Result<String> {
        let raw = self.expand_command_bytes(current_dir, selected)?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    /// Same, keeping file names that are not valid UTF-8 intact.
    pub fn expand_command_bytes(&self, current_dir: &Path, selected: &[FileEntry]) -> Result<Vec<u8>> {
        // Without a selection the action applies to the folder itself.
        let paths: Vec<&Path> = match selected {
            [] => vec![current_dir],
            all => all.iter().map(|e| e.path.as_path()).collect(),
        };
        let name = |p: &Path| p.file_name().unwrap_or(p.as_os_str()).to_owned();
        let uri = |p: &Path| OsString::from(gtk4::gio::File::for_path(p).uri().as_str());
        let parent = selected.first().and_then(|e| e.path.parent()).unwrap_or(current_dir);

        let mut out = Vec::with_capacity(self.command.len() + 64);
        let mut chars = self.command.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                continue;
            }
            let code = chars.next();
            let values: Vec<OsString> = match code {
                Some('f') => vec![paths[0].into()],
                Some('F') => paths.iter().map(OsString::from).collect(),
                Some('u') => vec![uri(paths[0])],
                Some('U') => paths.iter().map(|p| uri(p)).collect(),
                Some('n') => vec![name(paths[0])],
                Some('N') => paths.iter().map(|p| name(p)).collect(),
                Some('d') => vec![current_dir.into()],
                Some('D') => vec![parent.into()],
                other => {
                    out.push(b'%');
                    if let Some(c) = other.filter(|&c| c != '%') {
                        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                    continue;
                }
            };
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                let quoted = shlex::bytes::try_quote(value.as_bytes())
                    .map_err(|e| ThunderError::ShellQuote(e.to_string()))?;
                out.extend_from_slice(&quoted);
            }
        }
        Ok(out)
    }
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
    try_load_actions(paths).unwrap_or_else(|_| default_actions())
}

/// Like `load_actions`, but says what is wrong with the file instead of hiding it.
pub fn try_load_actions(paths: &XdgPaths) -> Result<Vec<CustomAction>> {
    match std::fs::read_to_string(&paths.actions_file) {
        Ok(raw) => toml::from_str::<ActionsFile>(&raw)
            .map(|f| f.actions)
            .map_err(|e| ThunderError::Config(format!("actions.toml: {}", e.message()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = atomic_write(&paths.actions_file, DEFAULT_ACTIONS_TOML.as_bytes());
            Ok(default_actions())
        }
        Err(e) => Err(ThunderError::from_io(&paths.actions_file, e)),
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

/// Runs a custom action and waits for it. The error says why the command failed, if it did.
/// The command keeps running when Thunder closes.
pub async fn spawn_action(
    action: &CustomAction,
    current_dir: &Path,
    selected: &[FileEntry],
) -> Result<()> {
    let script = action.expand_command_bytes(current_dir, selected)?;
    let shell = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
    // Not a pipe: a program that outlives Thunder would be killed when it writes a warning.
    let log = memory_file().map_err(|e| ThunderError::from_io(shell, e))?;
    let log_out = log.try_clone().map_err(|e| ThunderError::from_io(shell, e))?;
    let status = tokio::process::Command::new(shell)
        .arg("-c")
        .arg(OsStr::from_bytes(&script))
        .current_dir(current_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_out)
        .process_group(0)
        .status()
        .await
        .map_err(|e| ThunderError::from_io(shell, e))?;
    if status.success() {
        return Ok(());
    }
    let size = log.metadata().map_or(0, |m| m.len());
    let mut tail = vec![0; size.min(2048) as usize];
    let start = size - tail.len() as u64;
    let read = log.read_at(&mut tail, start).unwrap_or(0);
    let text = String::from_utf8_lossy(&tail[..read]).into_owned();
    let reason = match text.lines().map(str::trim).filter(|l| !l.is_empty()).next_back() {
        Some(line) => line.to_string(),
        None => status.to_string(),
    };
    Err(ThunderError::Op(format!("“{}” failed: {reason}", action.name)))
}

fn memory_file() -> std::io::Result<File> {
    // SAFETY: the name is a valid C string, and the new descriptor belongs to nobody else.
    unsafe {
        let fd = libc::memfd_create(c"thunder-action".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// How well a translation tagged `lang` fits the user's language: lower is better.
fn language_rank(lang: Option<&str>, wanted: &[String]) -> Option<usize> {
    match lang {
        None => Some(usize::MAX),
        Some(l) => wanted.iter().position(|w| w == l),
    }
}

/// Imports Xfce Thunar's `uca.xml` custom actions into Thunder's `CustomAction` format.
pub fn import_thunar_uca_xml(xml: &str) -> Result<Vec<CustomAction>> {
    let wanted: Vec<String> = gtk4::glib::language_names().iter().map(|l| l.to_string()).collect();
    import_uca(xml, &wanted)
}

fn import_uca(xml: &str, languages: &[String]) -> Result<Vec<CustomAction>> {
    const TYPES: [(&str, &str); 4] = [
        ("text-files", "text/"),
        ("image-files", "image/"),
        ("audio-files", "audio/"),
        ("video-files", "video/"),
    ];
    let bad = |e: &dyn std::fmt::Display| ThunderError::Config(format!("Invalid uca.xml: {e}"));

    let mut reader = Reader::from_str(xml);
    let mut actions = Vec::new();
    // Best text found so far for each field of the current action, with its language rank.
    let mut fields: HashMap<String, (usize, String)> = HashMap::new();
    let mut flags: Vec<String> = Vec::new();
    let mut in_action = false;
    let mut lang: Option<String> = None;
    let mut text = String::new();

    loop {
        match reader.read_event().map_err(|e| bad(&e))? {
            Event::Start(e) => {
                text.clear();
                lang = e
                    .try_get_attribute("xml:lang")
                    .ok()
                    .flatten()
                    .map(|a| a.value.to_string());
                if e.name().as_ref() == "action" {
                    in_action = true;
                    fields.clear();
                    flags.clear();
                }
            }
            Event::Empty(e) if in_action => flags.push(e.name().as_ref().to_string()),
            Event::Text(e) => text.push_str(&e),
            Event::CData(e) => text.push_str(&e),
            Event::GeneralRef(e) => match e.resolve_char_ref().map_err(|e| bad(&e))? {
                Some(c) => text.push(c),
                None => text.push_str(quick_xml::escape::resolve_predefined_entity(&e).unwrap_or_default()),
            },
            Event::End(e) => {
                let tag = e.name().as_ref().to_string();
                if tag != "action" {
                    if TYPES.iter().any(|(t, _)| *t == tag) || tag == "directories" || tag == "other-files" {
                        flags.push(tag);
                    } else if let Some(rank) = language_rank(lang.as_deref(), languages) {
                        let value = text.trim().to_string();
                        if fields.get(&tag).is_none_or(|(best, _)| rank < *best) {
                            fields.insert(tag, (rank, value));
                        }
                    }
                    text.clear();
                    continue;
                }
                in_action = false;
                let mut take = |key: &str| fields.remove(key).map(|(_, v)| v).unwrap_or_default();
                let (name, command) = (take("name"), take("command"));
                if name.is_empty() || command.is_empty() {
                    continue;
                }
                let has = |flag: &str| flags.iter().any(|f| f == flag);
                let mime_prefixes = if has("other-files") {
                    // Every file except the kinds that were left out.
                    TYPES.iter().filter(|(t, _)| !has(t)).map(|(_, m)| format!("!{m}")).collect()
                } else {
                    TYPES.iter().filter(|(t, _)| has(t)).map(|(_, m)| m.to_string()).collect()
                };
                let for_directories = has("directories");
                let typed = has("other-files") || TYPES.iter().any(|(t, _)| has(t));
                let patterns: Vec<String> =
                    take("patterns").split(';').map(str::trim).filter(|p| !p.is_empty()).map(String::from).collect();
                let id = match take("unique-id") {
                    id if id.is_empty() => {
                        name.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "-")
                    }
                    id => id,
                };
                actions.push(CustomAction {
                    id,
                    // Like Thunar, offer the action for several files only if it can take them.
                    multiple_selection: ["%F", "%D", "%N", "%U"].iter().any(|c| command.contains(c)),
                    // Thunar's %d is the folder that holds the file, which is %D here.
                    command: command.replace("%d", "%D"),
                    name,
                    description: take("description"),
                    icon: Some(take("icon")).filter(|i| !i.is_empty()).unwrap_or_else(default_icon),
                    patterns: if patterns.is_empty() { default_patterns() } else { patterns },
                    mime_prefixes,
                    for_directories,
                    for_files: typed || !for_directories,
                    shortcut: None,
                });
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::FileKind;

    fn entry(name: &str, mime: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            name: name.into(),
            path: Path::new("/data").join(name),
            kind: if is_dir { FileKind::Directory } else { FileKind::Regular },
            is_dir,
            size_bytes: 0,
            modified_ts: 0,
            mode: 0o644,
            mime: mime.into(),
            icon_name: String::new(),
            symlink_target: None,
            is_hidden: false,
            is_executable: false,
        }
    }

    const UCA: &str = r#"<actions><action>
        <icon>edit</icon><name>Convert &amp; send</name><name xml:lang="de">Umwandeln</name><name xml:lang="fr">Convertir</name>
        <unique-id>1</unique-id><command>a &gt; b &#38;&amp; c %F %d</command><patterns>*.png; *.txt</patterns>
        <image-files/><other-files/>
      </action><action><name>One</name><command>x %f</command><patterns>*</patterns><directories/></action></actions>"#;

    #[test]
    fn uca_text_with_entities_and_translations() {
        let plain = import_uca(UCA, &["C".into()]).unwrap();
        assert_eq!(plain[0].name, "Convert & send");
        assert_eq!(plain[0].command, "a > b && c %F %D");
        assert_eq!(plain[0].patterns, ["*.png", "*.txt"]);
        assert!(plain[0].multiple_selection);
        assert!(!plain[1].multiple_selection && plain[1].for_directories && !plain[1].for_files);
        assert_eq!(import_uca(UCA, &["fr".into(), "C".into()]).unwrap()[0].name, "Convertir");
        assert!(import_uca("<actions><action></actions>", &[]).is_err());
    }

    #[test]
    fn other_files_means_all_but_the_kinds_left_out() {
        let act = &import_uca(UCA, &[]).unwrap()[0];
        assert!(act.matches_selection(&[entry("a.png", "image/png", false)]));
        assert!(act.matches_selection(&[entry("a.png", "application/pdf", false)]));
        assert!(!act.matches_selection(&[entry("a.txt", "text/plain", false)]));
        assert!(!act.matches_selection(&[entry("a.png", "inode/directory", true)]));
    }

    #[test]
    fn commands_quote_names_and_uris() {
        let mut act = import_uca(UCA, &[]).unwrap().remove(0);
        act.command = "x %f %N %U %d %D 100%% %z".into();
        let files = [entry("a b.txt", "text/plain", false), entry("$(rm).txt", "text/plain", false)];
        assert_eq!(
            act.expand_command(Path::new("/"), &files).unwrap(),
            "x '/data/a b.txt' 'a b.txt' '$(rm).txt' 'file:///data/a%20b.txt' 'file:///data/$(rm).txt' / /data 100% %z"
        );
    }

    #[tokio::test]
    async fn a_failing_action_says_why() {
        let mut act = import_uca(UCA, &[]).unwrap().remove(0);
        let dir = std::env::temp_dir();
        act.command = "echo first >&2; echo disk on fire >&2; exit 3".into();
        let err = spawn_action(&act, &dir, &[]).await.unwrap_err().to_string();
        assert!(err.contains("disk on fire") && !err.contains("first"), "{err}");
        act.command = "exit 3".into();
        assert!(spawn_action(&act, &dir, &[]).await.unwrap_err().to_string().contains('3'));
        act.command = "true".into();
        spawn_action(&act, &dir, &[]).await.unwrap();
    }

    #[test]
    fn shipped_actions_are_valid() {
        let actions = default_actions();
        assert!(actions.len() >= 3);
        for act in actions {
            let script = act.expand_command(Path::new("/tmp"), &[entry("a", "text/plain", false)]).unwrap();
            let ok = std::process::Command::new("sh").args(["-n", "-c", &script]).status().unwrap();
            assert!(ok.success(), "{}: {script}", act.id);
        }
    }
}
