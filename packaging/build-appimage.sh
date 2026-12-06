#!/usr/bin/env bash
# Build an AppImage of the desktop app from an existing release build.
#
#   cargo build --release --locked
#   packaging/build-appimage.sh [version]
#
# Output: target/appimage/ES-60W_Scanner-<version>-x86_64.AppImage
set -euo pipefail

cd "$(dirname "$0")/.."
VERSION="${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
ARCH="${ARCH:-x86_64}"
APPIMAGETOOL_VERSION="1.9.1"

OUT=target/appimage
APPDIR="$OUT/AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" \
         "$APPDIR/usr/share/applications" \
         "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
         "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
         "$APPDIR/usr/share/metainfo"

install -m 755 target/release/es60w-gui target/release/es60w "$APPDIR/usr/bin/"
install -m 644 packaging/es60w.desktop "$APPDIR/usr/share/applications/"
install -m 644 packaging/icons/es60w-256.png "$APPDIR/usr/share/icons/hicolor/256x256/apps/es60w.png"
install -m 644 packaging/icons/es60w.svg "$APPDIR/usr/share/icons/hicolor/scalable/apps/es60w.svg"

# AppImage root: desktop entry, icon and entry point.
cp packaging/es60w.desktop "$APPDIR/es60w.desktop"
cp packaging/icons/es60w-256.png "$APPDIR/es60w.png"
ln -sf es60w.png "$APPDIR/.DirIcon"
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
# `AppImage --cli ...` runs the command-line tool instead of the desktop app.
if [ "$1" = "--cli" ]; then
    shift
    exec "$HERE/usr/bin/es60w" "$@"
fi
exec "$HERE/usr/bin/es60w-gui" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

# Keep the packaging tool out of the output folder.
TOOLDIR=target/tools
mkdir -p "$TOOLDIR"
TOOL="${APPIMAGETOOL:-$TOOLDIR/appimagetool-$APPIMAGETOOL_VERSION-$ARCH.AppImage}"
if [ ! -x "$TOOL" ]; then
    curl -fsSL -o "$TOOL" \
        "https://github.com/AppImage/appimagetool/releases/download/$APPIMAGETOOL_VERSION/appimagetool-$ARCH.AppImage"
    chmod 755 "$TOOL"
fi

TARGET="$OUT/ES-60W_Scanner-$VERSION-$ARCH.AppImage"
# Extract-and-run avoids needing FUSE (e.g. on CI runners).
APPIMAGE_EXTRACT_AND_RUN=1 ARCH="$ARCH" "$TOOL" --no-appstream "$APPDIR" "$TARGET"
echo "$TARGET"
