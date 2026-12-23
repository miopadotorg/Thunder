#!/usr/bin/env bash
set -euo pipefail

APP_NAME="thunder-fm"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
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

echo ""
echo "Thunder has been installed successfully!"
echo "Launch it from your app menu / launcher, or run: ${BIN_DIR}/${APP_NAME}"
