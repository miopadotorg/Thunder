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
- **Drag & Drop:** Move, copy or link between panes, tabs, the sidebar and other programs; drop a folder on the sidebar to bookmark it.
- **Undo & Redo (`Ctrl+Z` / `Ctrl+Shift+Z`)** for file operations.
- **Removable Drives & Network:** Mount, unmount and eject from the sidebar, and connect to `sftp://`, `smb://`, `nfs://`, `ftp://` and `davs://` servers through GVfs.
- **Desktop Integration:** "Open With" with a choice of default application, and "Show in folder" requests from other programs (`org.freedesktop.FileManager1`).
- **Inline Archive Browsing & Extraction:** Pure-Rust `.zip`, `.tar`, `.tar.gz`, and `.tgz` reader and creator with zip-slip traversal protection.
- **Transactional File Operations:** Async copy, move, trash (Freedesktop compliant), delete, and symlink with pause/resume, conflict resolution modal, and live throughput/ETA progress.
- **Built-in Bulk Renamer (`F2` / `Ctrl+R`):** Regex find/replace, numbering, case transforms, pure-Rust JPEG EXIF tags, live diff preview, and cyclic-safe two-phase execution.
- **Integrated Terminal Drawer (`F4`):** Native Linux PTY (`posix_openpt` + `AsyncFd`) with zero VTE dependency.
- **Fuzzy Filter (`Ctrl+F`) & Recursive Search**, **Custom Actions** (`actions.toml` with import from Thunar), **Native `inotify` Watcher**, **CPU-throttled Freedesktop Thumbnailer**, and optional **Vim Keybindings** (`:vim`).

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
./install.sh
```

To also make Thunder the program that opens folders:
```bash
./install.sh --default
```

The installer will:
1. Compile the optimized release binary (`target/release/thunder-fm`).
2. Install it to `~/.local/bin/thunder-fm`.
3. Install the scalable SVG icon to `~/.local/share/icons/hicolor/scalable/apps/thunder-fm.svg`.
4. Install the desktop entry to `~/.local/share/applications/thunder-fm.desktop`.
5. Copy default `thunder.toml` and `actions.toml` to `~/.config/thunder-fm/` (without overwriting existing files).
6. Refresh your icon and desktop application caches.
7. With `--default`: set Thunder as the handler for folders and register it for "Show in folder" requests.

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
# Open in a tab of the running window, or show a file in its folder:
thunder-fm --tab ~/Downloads
thunder-fm --select ~/Downloads/report.pdf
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
      ~/.local/share/dbus-1/services/org.freedesktop.FileManager1.service \
      ~/.local/share/icons/hicolor/scalable/apps/thunder-fm.svg
# Optionally remove configuration & session state:
rm -rf ~/.config/thunder-fm ~/.local/state/thunder-fm
```

---

## Keyboard Shortcuts

`F1` lists every command with its keys.

| Shortcut | Action |
| :--- | :--- |
| `Alt+Left` / `Right` / `Up` / `Home` | Back / Forward / Parent Folder / Home |
| `Ctrl+L` | Type a Path or a Command |
| `Ctrl+F` / `Ctrl+Shift+F` | Filter This Folder / Search in Subfolders |
| `F5` | Reload |
| `Ctrl+D` | Bookmark This Folder |
| `Ctrl+T` / `Ctrl+W` / `Ctrl+N` | New Tab / Close Tab / New Window |
| `Ctrl+1` / `2` / `3` | List / Icon / Compact View |
| `Ctrl++` / `Ctrl+-` / `Ctrl+0` | Larger / Smaller / Normal Icons |
| `Ctrl+H` | Show Hidden Files |
| `F3`, then `Tab` | Two Panes, Switch Pane |
| `Shift+F5` / `Shift+F6` | Copy / Move to the Other Pane |
| `F4` / `F9` / `Space` | Terminal / Sidebar / Preview Panel |
| `Ctrl+C` / `X` / `V` | Copy / Cut / Paste |
| `Ctrl+Shift+V` / `Ctrl+Shift+D` | Paste as Links / Duplicate |
| `Ctrl+Z` / `Ctrl+Shift+Z` | Undo / Redo |
| `F2` / `Ctrl+R` | Rename (bulk for several items) / Bulk Renamer |
| `Ctrl+Shift+N` | New Folder |
| `Delete` / `Shift+Delete` | Move to Trash / Delete Permanently |
| `Ctrl+S` / `Ctrl+Shift+I` | Select by Pattern / Invert Selection |
| `Alt+Return` | Properties |
| `j` `k` `h` `l` `g` `G` `/` | Vim Keys (turn on with `:vim` or in the menu) |

### Typed Commands

Press `Ctrl+L` (or `:` with Vim keys) and type a colon followed by a command:

`:cd <folder>`, `:mkdir <name>`, `:touch <name>`, `:sort <name|size|modified|kind|…> [asc|desc]`, `:opacity 45–100`, `:theme <id>`, `:accent <id>`, `:radius 0–14`, `:font 11–16`, `:folder-color <id>`, `:sync-term`, and the name of any command from `F1`, such as `:split` or `:empty-trash`.

## Custom Actions

Add your own entries to the context menu under **Menu → Custom Actions**, or edit `actions.toml`. An action is a shell command with a name, and optionally a shortcut, the file name patterns and types it applies to.

```toml
[[actions]]
id = "count-lines"
name = "Count Lines"
command = "wc -l -- %F > lines.txt"
patterns = ["*.txt", "*.md"]
shortcut = "Ctrl+Alt+C"
```

`%f` / `%F` are the first / all selected paths, `%u` / `%U` the same as URIs, `%n` / `%N` the names, `%d` the current folder, `%D` the folder of the first selected item. **Import from Thunar** in that dialog brings over your Thunar actions (`uca.xml`).

## Configuration Files

- `~/.config/thunder-fm/thunder.toml` — Settings, starting values and `[shortcuts]` (see [config/thunder.toml](config/thunder.toml))
- `~/.config/thunder-fm/actions.toml` — Custom Actions
- `~/.config/thunder-fm/folder_colors.json` — Per-folder color tags
- `~/.config/thunder-fm/bookmarks.json` — Saved bookmarks
- `~/.local/state/thunder-fm/session.json` — Tabs, pane split, view, appearance, and window size

## License

Licensed under the **GNU Affero General Public License v3.0 or later** (`AGPL-3.0-or-later`). See [LICENSE](LICENSE) for full terms.
