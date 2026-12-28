#!/bin/sh
# Installs the GigaEdge Enhance plugin for the current user. The official
# library build and the `quality48` model (MIT, Sber) are pinned by checksum
# and kept in vendor/gigaedge, so a second run only rebuilds the plugin.
set -eu
cd "$(dirname "$0")/.."
version=v1.0.0
model_commit=f1553bd1859bcef52d0037a0ebe4d17da293548e
model_sum=ff227f44600ca71fb54b4902c5ebe698ce812a110c2d4b400f96d959a69dde85
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=macos-arm64 sum=762fe6369b8f82bc268b03aa123d89e69b4c342b6339a22ac6003ced3cf880c9 ;;
  Darwin-x86_64) target=macos-x86_64 sum=52f80015f0be6861ddea077084d06798b3a52ff7962ec60249b0c22851cf841d ;;
  Linux-x86_64) target=linux sum=6836dc410d757eb7409dec477a85491c23cb2d2e26f2a24df41cfdb1ab5ee91b ;;
  *) echo "GigaEdge Enhance has no build for this system" >&2; exit 1 ;;
esac
command -v sha256sum >/dev/null || sha256sum() { shasum -a 256 "$@"; }

if [ ! -f vendor/gigaedge/quality48/model.onnx ]; then
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  curl -fL --progress-bar -o "$tmp/sdk.zip" \
    "https://github.com/salute-developers/giga-edge-enhance/releases/download/$version/gigaedge-enhance-$target-onnx-$version.zip"
  curl -fL --progress-bar -o "$tmp/model.onnx" \
    "https://huggingface.co/ai-sage/GigaEdge-Enhance/resolve/$model_commit/quality48/onnx/model.onnx"
  printf '%s  %s\n' "$sum" "$tmp/sdk.zip" "$model_sum" "$tmp/model.onnx" | sha256sum -c -

  unzip -q "$tmp/sdk.zip" -d "$tmp/sdk"
  mkdir -p vendor/gigaedge.new/quality48
  cp -R "$tmp/sdk/lib" "$tmp/sdk/share/licenses" "vendor/gigaedge.new/"
  # Link-time files: the versioned ONNX Runtime is the one loaded.
  rm -rf "vendor/gigaedge.new/lib/cmake" "vendor/gigaedge.new/lib/libonnxruntime.dylib"
  mv "$tmp/model.onnx" "vendor/gigaedge.new/quality48/"
  mv vendor/gigaedge.new vendor/gigaedge
fi

exec scripts/install-plugin.sh gigaedge vendor/gigaedge/lib vendor/gigaedge/quality48 vendor/gigaedge/licenses
