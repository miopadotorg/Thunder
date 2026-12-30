#!/usr/bin/env bash
set -euo pipefail

# --default also makes Thunder the program that opens folders, including for
# "Show in folder" in browsers and other programs.
make_default=false
case "${1:-}" in
    "") ;;
    --default) make_default=true ;;
    *) echo "Usage: $0 [--default]" >&2; exit 2 ;;
esac
cd -- "$(dirname -- "$0")"

APP_NAME="thunder-fm"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SERVICE_DIR="${HOME}/.local/share/dbus-1/services"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/thunder-fm"

echo "==> Building Thunder release binary..."
cargo build --release

echo "==> Installing binary to ${BIN_DIR}/${APP_NAME}..."
install -Dm755 "target/release/${APP_NAME}" "${BIN_DIR}/${APP_NAME}"

echo "==> Installing icon to ${ICON_DIR}/${APP_NAME}.svg..."
install -Dm644 "assets/${APP_NAME}.svg" "${ICON_DIR}/${APP_NAME}.svg"

echo "==> Installing desktop entry to ${APP_DIR}/${APP_NAME}.desktop..."
mkdir -p "${APP_DIR}"
sed "s|@BIN@|${BIN_DIR}/${APP_NAME}|g" "assets/${APP_NAME}.desktop" > "${APP_DIR}/${APP_NAME}.desktop"

echo "==> Installing default config (if missing) to ${CONFIG_DIR}..."
mkdir -p "${CONFIG_DIR}"
if [[ ! -f "${CONFIG_DIR}/thunder.toml" ]]; then
    install -m644 config/thunder.toml "${CONFIG_DIR}/thunder.toml"
fi
if [[ ! -f "${CONFIG_DIR}/actions.toml" ]]; then
    install -m644 config/actions.toml "${CONFIG_DIR}/actions.toml"
fi

echo "==> Updating desktop & icon caches..."
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${HOME}/.local/share/icons/hicolor" >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${APP_DIR}" >/dev/null 2>&1 || true
fi

if "${make_default}"; then
    echo "==> Making Thunder the default file manager..."
    mkdir -p "${SERVICE_DIR}"
    sed "s|@BIN@|${BIN_DIR}/${APP_NAME}|g" assets/org.freedesktop.FileManager1.service \
        > "${SERVICE_DIR}/org.freedesktop.FileManager1.service"
    if command -v xdg-mime >/dev/null 2>&1; then
        xdg-mime default "${APP_NAME}.desktop" inode/directory
    elif command -v gio >/dev/null 2>&1; then
        gio mime inode/directory "${APP_NAME}.desktop" >/dev/null
    else
        echo "Neither xdg-mime nor gio is installed: choose the default file manager in your desktop's settings." >&2
    fi
fi

echo ""
echo "Thunder has been installed successfully!"
echo "Launch it from your app menu / launcher, or run: ${BIN_DIR}/${APP_NAME}"
