#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
CARGO_TOML="$ROOT_DIR/Cargo.toml"
TARGET="x86_64-unknown-linux-gnu"
PACKAGE_ARCH="amd64"
VERSION="${VERSION:-$(awk -F ' *= *' '/^version *=/ { gsub(/"/, "", $2); print $2; exit }' "$CARGO_TOML")}"
DIST_DIR="${DIST_DIR:-$ROOT_DIR/dist}"
PACKAGE_NAME="ClipIt-${VERSION}-linux-x86_64"
BINARY_PATH="$ROOT_DIR/target/$TARGET/release/clip-it"

if [[ -z "$VERSION" ]]; then
    echo "Cannot read version from $CARGO_TOML" >&2
    exit 1
fi

mkdir -p "$DIST_DIR"
cargo build --manifest-path "$CARGO_TOML" --release --locked --target "$TARGET"

if [[ ! -x "$BINARY_PATH" ]]; then
    echo "Release binary not found: $BINARY_PATH" >&2
    exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/clip-it-linux.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

ARCHIVE_ROOT="$WORK_DIR/$PACKAGE_NAME"
mkdir -p "$ARCHIVE_ROOT"
install -m 0755 "$BINARY_PATH" "$ARCHIVE_ROOT/clip-it"
install -m 0644 "$ROOT_DIR/README.md" "$ARCHIVE_ROOT/README.md"
cp -R "$ROOT_DIR/docs" "$ARCHIVE_ROOT/docs"
cat > "$ARCHIVE_ROOT/INSTALL.txt" <<'INSTALL'
ClipIt for Ubuntu Linux (x86_64)

This Linux build starts the receiver with a system tray when run inside a
graphical desktop session. In a terminal or SSH session it safely falls back to
a headless receiver:

    ./clip-it

Use `./clip-it serve` to explicitly run headless, or `./clip-it --tray` to
request the tray application. The binary also supports sending files and
opening the browser-based panels:

    ./clip-it devices
    ./clip-it send --to 192.168.1.20:42490 photo.jpg
    ./clip-it pick photo.jpg
    ./clip-it configure

The first graphical launch installs the Nautilus Scripts entry and an XDG
login-startup entry for the current user. Ubuntu GNOME also needs the
AppIndicator extension enabled for the tray icon to be visible. The `.deb`
package installs its runtime dependencies automatically; for the portable
archive, install them first:

    sudo apt install libgtk-3-0 libxdo3 libappindicator3-1 xdg-utils

Use the .deb package for a system-wide installation, or keep this directory
when using the portable archive.
INSTALL

TAR_PATH="$DIST_DIR/$PACKAGE_NAME.tar.gz"
rm -f "$TAR_PATH"
tar -C "$WORK_DIR" -czf "$TAR_PATH" "$PACKAGE_NAME"

DEB_ROOT="$WORK_DIR/deb"
mkdir -p "$DEB_ROOT/DEBIAN" "$DEB_ROOT/usr/bin" "$DEB_ROOT/usr/share/doc/clip-it"
install -m 0755 "$BINARY_PATH" "$DEB_ROOT/usr/bin/clip-it"
install -m 0644 "$ROOT_DIR/README.md" "$DEB_ROOT/usr/share/doc/clip-it/README.md"
cp -R "$ROOT_DIR/docs" "$DEB_ROOT/usr/share/doc/clip-it/docs"
install -m 0644 "$ARCHIVE_ROOT/INSTALL.txt" "$DEB_ROOT/usr/share/doc/clip-it/INSTALL.txt"
cat > "$DEB_ROOT/DEBIAN/control" <<CONTROL
Package: clip-it
Version: $VERSION
Section: net
Priority: optional
Architecture: $PACKAGE_ARCH
Maintainer: ClipIt maintainers <diomchen@users.noreply.github.com>
Depends: libc6 (>= 2.35), libssl3 | libssl3t64, libgtk-3-0, libxdo3, libappindicator3-1 | libayatana-appindicator3-1, xdg-utils
Description: Small, fast LAN file transfer
 ClipIt transfers files directly between trusted devices on a local network.
 The Ubuntu package provides a tray receiver, Nautilus integration, and CLI sender.
CONTROL

DEB_PATH="$DIST_DIR/$PACKAGE_NAME.deb"
rm -f "$DEB_PATH"
dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DEB_PATH" >/dev/null
dpkg-deb --info "$DEB_PATH" >/dev/null

(
    cd "$DIST_DIR"
    sha256sum "${TAR_PATH##*/}" > "${TAR_PATH##*/}.sha256"
    sha256sum "${DEB_PATH##*/}" > "${DEB_PATH##*/}.sha256"
)

echo "Created $DEB_PATH"
echo "Created $TAR_PATH"
