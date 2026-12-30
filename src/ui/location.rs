// src/ui/location.rs — What a tab can show: a folder, a folder inside an archive, or the trash
use std::path::{Path, PathBuf};

use crate::fs::util::display_name;

pub use crate::config::TRASH_URI;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Dir(PathBuf),
    /// `inner` is the folder inside the archive, empty for its top level.
    Archive { file: PathBuf, inner: String },
    /// Everything in the trash folders of all mounted volumes.
    Trash,
}

impl Location {
    /// The location for a folder path; the home trash's own folder is shown as the trash.
    pub fn from_path(path: &Path, home_trash: &Path) -> Self {
        let text = path.as_os_str();
        if text == TRASH_URI || text == "trash:" || path == home_trash.join("files") {
            Location::Trash
        } else {
            Location::Dir(path.to_path_buf())
        }
    }

    /// The real folder shown, if there is one. Files can be created and dropped there.
    pub fn folder(&self) -> Option<&Path> {
        match self {
            Location::Dir(p) => Some(p),
            _ => None,
        }
    }

    /// The nearest real folder, for a terminal, a new tab or free space.
    pub fn nearest_folder(&self) -> PathBuf {
        match self {
            Location::Dir(p) => p.clone(),
            Location::Archive { file, .. } => file.parent().unwrap_or(Path::new("/")).to_path_buf(),
            Location::Trash => dirs::home_dir().unwrap_or_else(|| "/".into()),
        }
    }

    /// Form kept in saved sessions. Archives are reopened at the folder they are in.
    pub fn stored(&self) -> PathBuf {
        match self {
            Location::Trash => TRASH_URI.into(),
            other => other.nearest_folder(),
        }
    }

    pub fn title(&self) -> String {
        match self {
            Location::Dir(p) if Some(p) == dirs::home_dir().as_ref() => "Home".into(),
            Location::Dir(p) => display_name(p),
            Location::Archive { file, inner } if inner.is_empty() => display_name(file),
            Location::Archive { inner, .. } => inner.rsplit('/').next().unwrap_or(inner).to_string(),
            Location::Trash => "Trash".into(),
        }
    }

    /// Text shown when the path is edited.
    pub fn display(&self) -> String {
        match self {
            Location::Dir(p) => p.to_string_lossy().into_owned(),
            Location::Archive { file, inner } if inner.is_empty() => file.to_string_lossy().into_owned(),
            Location::Archive { file, inner } => format!("{}/{inner}", file.display()),
            Location::Trash => TRASH_URI.into(),
        }
    }

    /// The location one level up, and the path of the item there that leads back.
    pub fn parent(&self, home_trash: &Path) -> Option<(Location, PathBuf)> {
        match self {
            Location::Dir(p) => {
                let up = p.parent()?;
                Some((Location::from_path(up, home_trash), p.clone()))
            }
            Location::Archive { file, inner } if inner.is_empty() => {
                Some((Location::Dir(file.parent()?.to_path_buf()), file.clone()))
            }
            Location::Archive { file, inner } => {
                let up = inner.rsplit_once('/').map_or("", |(up, _)| up);
                Some((Location::Archive { file: file.clone(), inner: up.into() }, inner.into()))
            }
            Location::Trash => None,
        }
    }

    /// Whether it lies in `dir` or below it.
    pub fn is_inside(&self, dir: &Path) -> bool {
        match self {
            Location::Dir(p) => p.starts_with(dir),
            Location::Archive { file, .. } => file.starts_with(dir),
            Location::Trash => false,
        }
    }

    /// The same location after `from` was renamed or moved to `to`.
    pub fn renamed(&self, from: &Path, to: &Path) -> Option<Location> {
        let moved = |p: &Path| p.strip_prefix(from).ok().map(|rest| if rest.as_os_str().is_empty() { to.into() } else { to.join(rest) });
        match self {
            Location::Dir(p) => moved(p).map(Location::Dir),
            Location::Archive { file, inner } => {
                moved(file).map(|file| Location::Archive { file, inner: inner.clone() })
            }
            Location::Trash => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_lead_back_to_the_child() {
        let trash = Path::new("/home/u/.local/share/Trash");
        let up = |l: &Location| l.parent(trash);
        assert_eq!(up(&Location::Dir("/a/b".into())), Some((Location::Dir("/a".into()), "/a/b".into())));
        assert_eq!(up(&Location::Dir("/".into())), None);
        assert_eq!(up(&Location::Trash), None);
        assert_eq!(up(&Location::Dir(trash.join("files/old"))), Some((Location::Trash, trash.join("files/old"))));

        let deep = Location::Archive { file: "/a/x.zip".into(), inner: "one/two".into() };
        let (mid, child) = up(&deep).unwrap();
        assert_eq!((mid.display().as_str(), child.to_str()), ("/a/x.zip/one", Some("one/two")));
        let (top, _) = up(&mid).unwrap();
        assert_eq!(up(&top), Some((Location::Dir("/a".into()), "/a/x.zip".into())));
    }

    #[test]
    fn renaming_a_folder_moves_the_locations_inside() {
        let l = Location::Dir("/a/b/c".into());
        assert_eq!(l.renamed(Path::new("/a/b"), Path::new("/z")), Some(Location::Dir("/z/c".into())));
        assert_eq!(l.renamed(Path::new("/a/b/c"), Path::new("/z")), Some(Location::Dir("/z".into())));
        assert_eq!(l.renamed(Path::new("/a/bb"), Path::new("/z")), None);
    }
}
