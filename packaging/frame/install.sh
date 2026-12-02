#!/bin/sh
# Installs oriel for the current user on a Steam Frame and adds it to Steam.
# Run it again with a newer version to update; pairings and screens are kept.
#
#   ./install.sh              install or update
#   ./install.sh --uninstall  remove it (but not the settings)
set -eu

here=$(dirname "$(readlink -f "$0")")
data=${XDG_DATA_HOME:-$HOME/.local/share}
app=$data/oriel-vr
entry=$data/applications/oriel-vr.desktop
bin=$HOME/.local/bin/oriel

if [ "${1:-}" = --uninstall ]; then
  rm -rf "$app" "$entry"
  if [ -L "$bin" ]; then rm -f "$bin"; fi
  echo "Removed. Its entry in Steam can be removed there (Manage, Remove non-Steam game)."
  exit 0
fi

if [ "$(uname -m)" != aarch64 ]; then
  echo "This is the build for the Steam Frame (ARM64), not for this computer." >&2
  exit 1
fi
first=1
if [ -e "$app" ]; then first=; fi

# Beside the old one, so that a running one is not cut off.
rm -rf "$app.new"
mkdir -p "$app.new" "$data/applications" "$(dirname "$bin")"
cp -R "$here/." "$app.new/"
if ! LD_LIBRARY_PATH='' "$app.new/oriel" --version; then
  rm -rf "$app.new"
  echo "oriel does not run on this version of SteamOS; nothing was changed." >&2
  exit 1
fi
rm -rf "$app.old"
if [ -e "$app" ]; then mv "$app" "$app.old"; fi
mv "$app.new" "$app"
rm -rf "$app.old"
if [ ! -e "$bin" ] || [ -L "$bin" ]; then ln -sf "$app/oriel" "$bin"; fi

cat > "$entry" <<ENTRY
[Desktop Entry]
Type=Application
Name=oriel
Comment=Your computer's screens in the room
Exec="$app/oriel-vr"
Icon=$app/oriel.png
Terminal=false
Categories=Network;RemoteAccess;
ENTRY
chmod +x "$entry"
echo "Installed to $app."

# Only once: Steam adds another entry each time.
if [ -z "$first" ]; then
  echo "Its entry in Steam starts the new version."
elif command -v steamos-add-to-steam > /dev/null && steamos-add-to-steam "$entry"; then
  echo "Added to Steam: start \"oriel\" from the library, under Non-Steam."
else
  echo "Add it to Steam in desktop mode: right-click oriel in the application menu, Add to Steam."
fi
if ! id -nG | tr ' ' '\n' | grep -qx input; then
  echo "Note: this user is not in the \"input\" group, so oriel may not see the keyboard and mouse."
fi
