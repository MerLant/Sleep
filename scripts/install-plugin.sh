#!/bin/sh
# Builds a plugin from plugins/ and installs it for the current user, together
# with the files it needs: install-plugin.sh NAME [FILE...]
set -eu
cd "$(dirname "$0")/.."
name=${1:?"usage: install-plugin.sh NAME [FILE...]"}
shift
case "$name" in *[!a-z0-9_-]*) echo "bad plugin name: $name" >&2; exit 1 ;; esac
[ -f "plugins/$name/Cargo.toml" ] || { echo "no such plugin: $name" >&2; exit 1; }
case "$(uname -s)" in
  Darwin) plugins="$HOME/Library/Application Support/sleep/plugins" extension=dylib ;;
  *) plugins="${XDG_CONFIG_HOME:-$HOME/.config}/sleep/plugins" extension=so ;;
esac

cargo build --release -p "sleep-plugin-$name"
# A new folder each time: overwriting a library that is loaded breaks it.
rm -rf "${plugins:?}/$name"
mkdir -p "$plugins/$name"
for file; do cp -R "$file" "$plugins/$name/"; done
cp "${CARGO_TARGET_DIR:-target}/release/libsleep_plugin_$(echo "$name" | tr - _).$extension" \
  "$plugins/$name/plugin.$extension"
echo "$plugins/$name"
