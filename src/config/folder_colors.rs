// src/config/folder_colors.rs — Per-folder color tags + pure-Rust glossy SDF folder icon renderer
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
    pub hex: &'static str,
    pub top_rgb: [u8; 3],
    pub bottom_rgb: [u8; 3],
    pub tab_rgb: [u8; 3],
}

pub const FOLDER_SWATCHES: &[FolderSwatch] = &[
    FolderSwatch {
        id: "blue",
        label: "Blue",
        hex: "#38bdf8",
        top_rgb: [96, 198, 255],
        bottom_rgb: [14, 132, 232],
        tab_rgb: [42, 162, 245],
    },
    FolderSwatch {
        id: "purple",
        label: "Purple",
        hex: "#a78bfa",
        top_rgb: [190, 162, 255],
        bottom_rgb: [124, 58, 237],
        tab_rgb: [152, 108, 248],
    },
    FolderSwatch {
        id: "pink",
        label: "Pink",
        hex: "#f472b6",
        top_rgb: [255, 148, 206],
        bottom_rgb: [219, 39, 119],
        tab_rgb: [240, 92, 164],
    },
    FolderSwatch {
        id: "red",
        label: "Red",
        hex: "#fb7185",
        top_rgb: [255, 134, 148],
        bottom_rgb: [225, 29, 72],
        tab_rgb: [244, 72, 106],
    },
    FolderSwatch {
        id: "orange",
        label: "Orange",
        hex: "#fb923c",
        top_rgb: [255, 178, 102],
        bottom_rgb: [234, 88, 12],
        tab_rgb: [249, 132, 54],
    },
    FolderSwatch {
        id: "yellow",
        label: "Yellow",
        hex: "#facc15",
        top_rgb: [255, 228, 92],
        bottom_rgb: [202, 138, 4],
        tab_rgb: [242, 192, 32],
    },
    FolderSwatch {
        id: "green",
        label: "Green",
        hex: "#34d399",
        top_rgb: [94, 234, 176],
        bottom_rgb: [5, 150, 105],
        tab_rgb: [36, 194, 138],
    },
    FolderSwatch {
        id: "teal",
        label: "Teal",
        hex: "#2dd4bf",
        top_rgb: [94, 234, 212],
        bottom_rgb: [13, 148, 136],
        tab_rgb: [42, 196, 180],
    },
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

/// Pure-Rust anti-aliased signed-distance-field (SDF) macOS Tahoe-style folder icon renderer.
/// Returns `size * size * 4` RGBA8 bytes with smooth vertical gradient, tab, highlight & shadow.
pub fn render_folder_icon_rgba(swatch: &FolderSwatch, size: u32) -> Vec<u8> {
    let s = size.max(8) as usize;
    let mut out = vec![0u8; s * s * 4];
    let inv = 1.0 / (s as f32);

    let lerp_rgb = |a: [u8; 3], b: [u8; 3], t: f32| -> [f32; 3] {
        let t = t.clamp(0.0, 1.0);
        [
            a[0] as f32 + (b[0] as f32 - a[0] as f32) * t,
            a[1] as f32 + (b[1] as f32 - a[1] as f32) * t,
            a[2] as f32 + (b[2] as f32 - a[2] as f32) * t,
        ]
    };

    // Normalized rounded-box SDF (0..1 space)
    let sd_rrect = |px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32| -> f32 {
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let hx = (x1 - x0) * 0.5 - r;
        let hy = (y1 - y0) * 0.5 - r;
        let dx = (px - cx).abs() - hx;
        let dy = (py - cy).abs() - hy;
        let ox = dx.max(0.0);
        let oy = dy.max(0.0);
        (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - r
    };

    let aa = inv * 1.15;

    for y in 0..s {
        let py = (y as f32 + 0.5) * inv;
        for x in 0..s {
            let px = (x as f32 + 0.5) * inv;

            // Back folder plate & tab
            let d_back_main = sd_rrect(px, py, 0.08, 0.22, 0.92, 0.85, 0.085);
            let d_tab = sd_rrect(px, py, 0.08, 0.14, 0.44, 0.38, 0.065);
            let d_back = d_back_main.min(d_tab);

            // Front rounded folder body
            let d_front = sd_rrect(px, py, 0.075, 0.30, 0.925, 0.86, 0.09);

            // Subtle drop shadow under front body
            let d_shadow = sd_rrect(px, py, 0.08, 0.33, 0.92, 0.885, 0.09);

            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;

            let blend = |r: &mut f32, g: &mut f32, b: &mut f32, a: &mut f32, sr: f32, sg: f32, sb: f32, sa: f32| {
                let na = sa + *a * (1.0 - sa);
                if na > 0.0001 {
                    *r = (sr * sa + *r * *a * (1.0 - sa)) / na;
                    *g = (sg * sa + *g * *a * (1.0 - sa)) / na;
                    *b = (sb * sa + *b * *a * (1.0 - sa)) / na;
                    *a = na;
                }
            };

            // Layer 1: soft shadow
            if d_shadow < 0.045 {
                let sa = ((0.045 - d_shadow) / 0.065).clamp(0.0, 1.0) * 0.24;
                blend(&mut r, &mut g, &mut b, &mut a, 0.0, 0.0, 0.0, sa);
            }

            // Layer 2: back plate + tab
            let back_cov = ((aa - d_back) / (2.0 * aa)).clamp(0.0, 1.0);
            if back_cov > 0.0 {
                let t_tab = ((py - 0.14) / 0.30).clamp(0.0, 1.0);
                let base = lerp_rgb(swatch.tab_rgb, swatch.bottom_rgb, t_tab * 0.45);
                blend(
                    &mut r,
                    &mut g,
                    &mut b,
                    &mut a,
                    base[0] * 0.90,
                    base[1] * 0.90,
                    base[2] * 0.90,
                    back_cov,
                );
            }

            // Layer 3: front body with vertical gradient + top specular sheen
            let front_cov = ((aa - d_front) / (2.0 * aa)).clamp(0.0, 1.0);
            if front_cov > 0.0 {
                let t = ((py - 0.30) / 0.56).clamp(0.0, 1.0);
                let mut col = lerp_rgb(swatch.top_rgb, swatch.bottom_rgb, t);
                // Crisp subtle inner top highlight simulating glass edge
                if py < 0.365 {
                    let sheen = ((0.365 - py) / 0.065).clamp(0.0, 1.0) * 34.0;
                    col[0] = (col[0] + sheen).min(255.0);
                    col[1] = (col[1] + sheen).min(255.0);
                    col[2] = (col[2] + sheen).min(255.0);
                }
                // Subtle diagonal glass gloss strip
                let gloss = ((0.55 - (px * 0.45 + (py - 0.30))).max(0.0)).min(0.25) * 36.0;
                col[0] = (col[0] + gloss).min(255.0);
                col[1] = (col[1] + gloss).min(255.0);
                col[2] = (col[2] + gloss).min(255.0);

                blend(&mut r, &mut g, &mut b, &mut a, col[0], col[1], col[2], front_cov);
            }

            let idx = (y * s + x) * 4;
            out[idx] = r.round().clamp(0.0, 255.0) as u8;
            out[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            out[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    out
}

/// Pure-Rust anti-aliased colored dot renderer (`size * size * 4` RGBA8).
/// Used for swatch buttons and List View folder tag dots so colors render
/// identically regardless of the user's GTK theme CSS.
pub fn render_dot_rgba(rgb: [u8; 3], size: u32, ring: bool) -> Vec<u8> {
    let s = size.max(6) as usize;
    let mut out = vec![0u8; s * s * 4];
    let c = (s as f32) * 0.5;
    let outer_r = c - 1.0;
    let fill_r = if ring { outer_r - 2.2 } else { outer_r - 0.6 };
    let aa = 1.0f32;

    for y in 0..s {
        let dy = (y as f32 + 0.5) - c;
        for x in 0..s {
            let dx = (x as f32 + 0.5) - c;
            let dist = (dx * dx + dy * dy).sqrt();

            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;

            let blend = |r: &mut f32, g: &mut f32, b: &mut f32, a: &mut f32, sr: f32, sg: f32, sb: f32, sa: f32| {
                let na = sa + *a * (1.0 - sa);
                if na > 0.0001 {
                    *r = (sr * sa + *r * *a * (1.0 - sa)) / na;
                    *g = (sg * sa + *g * *a * (1.0 - sa)) / na;
                    *b = (sb * sa + *b * *a * (1.0 - sa)) / na;
                    *a = na;
                }
            };

            if ring {
                let ring_cov = ((outer_r - dist + aa * 0.5) / aa).clamp(0.0, 1.0);
                if ring_cov > 0.0 {
                    blend(&mut r, &mut g, &mut b, &mut a, 255.0, 255.0, 255.0, ring_cov * 0.95);
                }
            }

            let fill_cov = ((fill_r - dist + aa * 0.5) / aa).clamp(0.0, 1.0);
            if fill_cov > 0.0 {
                // Subtle top specular highlight
                let boost = ((-dy / c).max(0.0) * 28.0).min(28.0);
                blend(
                    &mut r,
                    &mut g,
                    &mut b,
                    &mut a,
                    (rgb[0] as f32 + boost).min(255.0),
                    (rgb[1] as f32 + boost).min(255.0),
                    (rgb[2] as f32 + boost).min(255.0),
                    fill_cov,
                );
            }

            let idx = (y * s + x) * 4;
            out[idx] = r.round().clamp(0.0, 255.0) as u8;
            out[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            out[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    out
}
