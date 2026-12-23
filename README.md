# Thunder

An ultra-fast, native Linux **GTK4** file manager written in **Rust** — a modern, frosted-glass spiritual successor to Xfce's Thunar with zero Electron, WebView, or libadwaita bloat.

## Features

- **Zero Blocking I/O:** Dedicated Tokio worker pools stream directories in 256-entry batches, run `statvfs`, parse `/proc/self/mountinfo`, sniff MIME magic bytes, and handle remote mounts with timeouts — the UI thread only renders and handles input.
- **Virtualized List & Grid Views:** `GtkColumnView` and `GtkGridView` share a single `GListModel` pipeline (`ListStore -> FilterListModel -> SortListModel -> MultiSelection`) for smooth browsing of 100,000+ files.
- **Adaptive Single-Root Tree & Sidebar:** Shows **only** your `Home` subtree when inside `~`, and automatically switches to `Filesystem (/)` when outside — with Places, Devices/Mounts, Network, Bookmarks, and a live Disk Usage meter.
- **Glass & Aesthetics Studio:**
  - Live **Transparency / Opacity slider** (`45%` – `100%`)
  - **6 Glass Themes:** Tahoe Glass, Obsidian, Midnight, Aurora, Rose Quartz, and Native
  - **Accent Color swatches**, **Corner Radius** (`0–14px`), **Font Size** (`11–16px`), **Alternating Rows**, and **Compact Rows**
  - **Per-Folder & Default Folder Coloring** rendered with pure-Rust glossy anti-aliased SDF icons across List View, Grid View, Sidebar Tree, Bookmarks, and Inspector (right-click any folder to tag it)
- **Quick-Look Preview Inspector (`Space`):** Off-thread image previews (with dimensions & EXIF), text/code snippets, archive listings, folder counts, and quick actions.
- **Dual-Pane (`F3`) & Tabs (`Ctrl+T`):** Middle-click to close tabs, drag to reorder, session persistence across restarts.
- **Inline Archive Browsing & Extraction:** Pure-Rust `.zip`, `.tar`, `.tar.gz`, and `.tgz` reader with zip-slip traversal protection.
- **Transactional File Operations:** Async copy, move, trash (Freedesktop compliant), delete, and symlink with pause/resume, conflict resolution modal, and live throughput/ETA progress.
- **Built-in Bulk Renamer (`F2` / `Ctrl+R`):** Regex find/replace, numbering, case transforms, pure-Rust JPEG EXIF tags, live diff preview, and cyclic-safe two-phase execution.
- **Integrated Terminal Drawer (`F4`):** Native Linux PTY (`posix_openpt` + `AsyncFd`) with zero VTE dependency.
- **Fuzzy Filter (`Ctrl+F`) & Recursive Search**, **Custom Actions** (`actions.toml` + Thunar `uca.xml` import), **Native `inotify` Watcher**, **CPU-throttled Freedesktop Thumbnailer**, and optional **Vim Keybindings** (`:vim`).

---

## Step-by-Step Installation

### 1. Install System Dependencies

#### Fedora Linux
```bash
sudo dnf install -y rust cargo gtk4-devel gcc pkg-config
```

#### Arch Linux
```bash
sudo pacman -S --needed rust gtk4 base-devel pkgconf
```

#### Debian / Ubuntu
```bash
sudo apt update
sudo apt install -y cargo rustc libgtk-4-dev build-essential pkg-config
```

#### openSUSE Tumbleweed
```bash
sudo zypper install -y rust cargo gtk4-devel gcc pkg-config
```

### 2. Clone the Repository
```bash
git clone https://github.com/miopadotorg/Thunder.git
cd Thunder
```

### 3. Run the Installer Script
```bash
chmod +x install.sh
./install.sh
```

The installer will:
1. Compile the optimized release binary (`target/release/thunder-fm`).
2. Install it to `~/.local/bin/thunder-fm`.
3. Install the scalable SVG icon to `~/.local/share/icons/hicolor/scalable/apps/thunder-fm.svg`.
4. Install the desktop entry to `~/.local/share/applications/thunder-fm.desktop`.
5. Copy default `thunder.toml` and `actions.toml` to `~/.config/thunder-fm/` (without overwriting existing files).
6. Refresh your icon and desktop application caches.

### 4. Ensure `~/.local/bin` is on your `PATH`
If `thunder-fm` isn't found in your shell, add this to `~/.bashrc` or `~/.zshrc`:
```bash
export PATH="$HOME/.local/bin:$PATH"
```

### 5. Launch Thunder
```bash
thunder-fm
# Or open a specific directory:
thunder-fm ~/Projects
```
It will also appear automatically in your desktop menu / application launcher (e.g. **launchpad-l**, Rofi, Fuzzel, GNOME, KDE) as **Thunder**.

### Manual Build & Test (Optional)
```bash
# Run the backend integration test suite
cargo test

# Build release binary manually
cargo build --release
./target/release/thunder-fm
```

### Uninstall
```bash
rm -f ~/.local/bin/thunder-fm \
      ~/.local/share/applications/thunder-fm.desktop \
      ~/.local/share/icons/hicolor/scalable/apps/thunder-fm.svg
# Optionally remove configuration & session state:
rm -rf ~/.config/thunder-fm ~/.local/state/thunder-fm
```

---

## Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `F1` | Show Keyboard Shortcuts |
| `F2` | Quick Rename (1 item) / Bulk Rename (multi-select) |
| `F3` / `:split` | Toggle Dual-Pane Split View |
| `F4` / `:term` | Toggle Integrated Terminal Drawer |
| `F5` | Refresh Current Folder |
| `F9` | Toggle Sidebar |
| `Space` | Toggle Quick-Look Preview Inspector |
| `Ctrl+L` / `:` | Edit Path or Run Command (`:opacity`, `:theme`, `:accent`, `:radius`, `:font`, `:folder-color`, `:vim`, `:mkdir`, `:touch`) |
| `Ctrl+F` / `/` | Fuzzy Filter / Recursive Search |
| `Ctrl+Shift+N` | Create New Folder |
| `Ctrl+T` / `Ctrl+W` | New Tab / Close Tab |
| `Ctrl+H` | Show / Hide Hidden Files |
| `Ctrl+D` | Bookmark Current Folder |
| `Ctrl+R` | Open Bulk Renamer |
| `Ctrl+C` / `X` / `V` | Copy / Cut / Paste |
| `Delete` | Move Selection to Trash |
| `Tab` | Switch Active Pane (Dual-Pane) |
| `Alt+Left / Right / Up` | Back / Forward / Parent Folder |
| `j / k / h / l / g / G` | Vim Navigation (toggle with `:vim` or menu) |

## Configuration Files

- `~/.config/thunder-fm/thunder.toml` — Main settings & defaults
- `~/.config/thunder-fm/actions.toml` — Custom Actions (`%f`, `%F`, `%n`, `%N`, `%d`, `%D` + Thunar `uca.xml` import)
- `~/.config/thunder-fm/folder_colors.json` — Per-folder color tags
- `~/.config/thunder-fm/bookmarks.json` — Saved bookmarks
- `~/.local/state/thunder-fm/session.json` — Persisted tabs, pane split, opacity, theme, and window geometry

## License

Licensed under the **GNU Affero General Public License v3.0 or later** (`AGPL-3.0-or-later`). See [LICENSE](LICENSE) for full terms.
