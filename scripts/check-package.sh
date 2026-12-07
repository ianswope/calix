#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
python3 "$ROOT_DIR/scripts/check-flatpak-sources.py"
APP_ID="com.smallswope.Calix"
VERSION="$(grep -m1 '^version =' "$ROOT_DIR/Cargo.toml" | cut -d '"' -f2)"
PACKAGE="calix-$VERSION-linux-$(uname -m)"
ARCHIVE="$ROOT_DIR/target/dist/$PACKAGE.tar.gz"
CHECK_DIR="$(mktemp -d)"
trap 'rm -rf "$CHECK_DIR"' EXIT

"$ROOT_DIR/scripts/build-release.sh"
tar -C "$CHECK_DIR" -xzf "$ARCHIVE"

STAGE="$CHECK_DIR/$PACKAGE"
PREFIX="$CHECK_DIR/prefix"
# An install from before the app ID moved to com.smallswope, which installing
# over must clear away rather than leave as a second launcher entry.
LEGACY_APP_ID="com.ianswope.Calix"
install -Dm644 /dev/null "$PREFIX/share/applications/$LEGACY_APP_ID.desktop"
install -Dm644 /dev/null "$PREFIX/share/icons/hicolor/scalable/apps/$LEGACY_APP_ID.svg"
install -Dm644 /dev/null "$PREFIX/share/metainfo/$LEGACY_APP_ID.metainfo.xml"
PREFIX="$PREFIX" "$STAGE/install.sh"
test ! -e "$PREFIX/share/applications/$LEGACY_APP_ID.desktop"
test ! -e "$PREFIX/share/icons/hicolor/scalable/apps/$LEGACY_APP_ID.svg"
test ! -e "$PREFIX/share/metainfo/$LEGACY_APP_ID.metainfo.xml"

test -x "$PREFIX/bin/calix"
test -x "$STAGE/install.sh"
test -x "$STAGE/uninstall.sh"
test -f "$PREFIX/share/applications/$APP_ID.desktop"
test -f "$PREFIX/share/icons/hicolor/scalable/apps/$APP_ID.svg"
test -f "$PREFIX/share/metainfo/$APP_ID.metainfo.xml"
test -f "$PREFIX/share/doc/calix/README.md"
test -f "$PREFIX/share/doc/calix/CHANGELOG.md"
test -f "$PREFIX/share/doc/calix/LICENSE"
grep -Fqx "Exec=$PREFIX/bin/calix" "$PREFIX/share/applications/$APP_ID.desktop"
desktop-file-validate "$PREFIX/share/applications/$APP_ID.desktop"
appstreamcli validate --no-net "$PREFIX/share/metainfo/$APP_ID.metainfo.xml"
"$PREFIX/bin/calix" --version

PREFIX="$PREFIX" "$STAGE/uninstall.sh"
test ! -e "$PREFIX/bin/calix"
test ! -e "$PREFIX/share/applications/$APP_ID.desktop"
test ! -e "$PREFIX/share/icons/hicolor/scalable/apps/$APP_ID.svg"
test ! -e "$PREFIX/share/metainfo/$APP_ID.metainfo.xml"
test ! -e "$PREFIX/share/doc/calix"

echo "Release archive install/uninstall check passed."
