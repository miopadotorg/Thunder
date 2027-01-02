// src/config/folder_colors.rs — Colors the user gave to folders
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use crate::config::atomic_write;
use crate::error::{Result, ThunderError};
use crate::runtime::RuntimeHub;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderSwatch {
    pub id: &'static str,
    pub label: &'static str,
    pub rgb: [u8; 3],
}

pub const FOLDER_SWATCHES: &[FolderSwatch] = &[
    FolderSwatch { id: "blue", label: "Blue", rgb: [0x6f, 0xa3, 0xd0] },
    FolderSwatch { id: "purple", label: "Plum", rgb: [0xa5, 0x86, 0xc2] },
    FolderSwatch { id: "pink", label: "Rose", rgb: [0xd9, 0x8a, 0xa0] },
    FolderSwatch { id: "red", label: "Brick", rgb: [0xcb, 0x63, 0x50] },
    FolderSwatch { id: "orange", label: "Orange", rgb: [0xdd, 0x8f, 0x45] },
    FolderSwatch { id: "yellow", label: "Straw", rgb: [0xdf, 0xbd, 0x5c] },
    FolderSwatch { id: "green", label: "Moss", rgb: [0x86, 0xa8, 0x58] },
    FolderSwatch { id: "teal", label: "Teal", rgb: [0x4f, 0x9e, 0x98] },
];

pub fn swatch_by_id(id: &str) -> Option<&'static FolderSwatch> {
    FOLDER_SWATCHES
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(id))
}

/// Thread-safe store mapping folder paths to color swatch IDs.
/// Persisted atomically to `$XDG_CONFIG_HOME/thunder-fm/folder_colors.json`.
#[derive(Clone)]
pub struct FolderColorStore {
    path: Arc<PathBuf>,
    map: Arc<RwLock<HashMap<PathBuf, String>>>,
    saving: Arc<Mutex<()>>,
}

impl FolderColorStore {
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<HashMap<String, String>>(&raw).ok())
            .map(|raw_map| {
                raw_map
                    .into_iter()
                    .filter(|(_, v)| swatch_by_id(v).is_some())
                    .map(|(k, v)| (PathBuf::from(k), v.to_ascii_lowercase()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path: Arc::new(path),
            map: Arc::new(RwLock::new(map)),
            saving: Arc::default(),
        }
    }

    pub fn get(&self, path: &Path) -> Option<String> {
        self.map.read().get(path).cloned()
    }

    pub fn explicit_swatch(&self, path: &Path) -> Option<&'static FolderSwatch> {
        self.map.read().get(path).and_then(|id| swatch_by_id(id))
    }

    /// Resolves the effective swatch: explicit per-folder tag overrides `default_color`.
    pub fn effective_swatch(&self, path: &Path, default_color: &str) -> Option<&'static FolderSwatch> {
        if let Some(s) = self.explicit_swatch(path) {
            return Some(s);
        }
        if default_color.eq_ignore_ascii_case("system") || default_color.is_empty() {
            None
        } else {
            swatch_by_id(default_color)
        }
    }

    fn assign(&self, paths: &[PathBuf], color_id: Option<&str>) {
        let mut map = self.map.write();
        for p in paths {
            match color_id.and_then(swatch_by_id) {
                Some(sw) => map.insert(p.clone(), sw.id.to_string()),
                None => map.remove(p),
            };
        }
    }

    pub fn set_many(&self, paths: &[PathBuf], color_id: Option<&str>, runtime: &RuntimeHub) {
        self.assign(paths, color_id);
        let store = self.clone();
        runtime.spawn_save(move || {
            let _ = store.save_sync();
        });
    }

    pub fn set_many_sync(&self, paths: &[PathBuf], color_id: Option<&str>) -> Result<()> {
        self.assign(paths, color_id);
        self.save_sync()
    }

    pub fn save_sync(&self) -> Result<()> {
        // Held while writing, so that an older state can never replace a newer one.
        let _saving = self.saving.lock();
        let serialized: BTreeMap<String, String> = self
            .map
            .read()
            .iter()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.clone())))
            .collect();
        let raw = serde_json::to_string_pretty(&serialized)
            .map_err(|e| ThunderError::Config(e.to_string()))?;
        atomic_write(&self.path, raw.as_bytes())
    }

    /// Follows folders that were moved or renamed, so they keep their color.
    pub fn renamed(&self, pairs: &[(PathBuf, PathBuf)], runtime: &RuntimeHub) {
        let mut moved = Vec::new();
        {
            let mut map = self.map.write();
            for (from, to) in pairs {
                let keys: Vec<PathBuf> = map.keys().filter(|k| k.starts_with(from)).cloned().collect();
                for key in keys {
                    let (Ok(rest), Some(color)) = (key.strip_prefix(from), map.remove(&key)) else { continue };
                    let new = if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) };
                    moved.push((new, color));
                }
            }
            if moved.is_empty() {
                return;
            }
            map.extend(moved);
        }
        let store = self.clone();
        runtime.spawn_save(move || {
            let _ = store.save_sync();
        });
    }
}
