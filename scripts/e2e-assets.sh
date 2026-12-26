#!/usr/bin/env bash
# Download what the end-to-end tests need, pinned by version and SHA-256, into
# target/e2e-assets. This is the only step that uses the network: the tests
# themselves run without it.
set -euo pipefail

cd "$(dirname "$0")/.."
dest="${EHT_E2E_ASSETS:-}"
if [ -z "$dest" ]; then
  # Where cargo puts what it builds, as its configuration has it.
  target="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
  dest="$target/e2e-assets"
fi

# jcode: https://github.com/1jehuang/jcode (MIT). Hashes are those of the
# SHA256SUMS file of the release.
jcode_version=v1.11.7
case "$(uname -s)-$(uname -m)" in
Linux-x86_64) jcode=linux-x86_64 sum=b8188deb7f65b1297570bfff213e8e891538895ecf7719018e89810132c7372f ;;
Linux-aarch64) jcode=linux-aarch64 sum=9345b28ede59b6154555aef2675e0eeb6ec3a06499d490b71db3fe79c5c7b03e ;;
Darwin-x86_64) jcode=macos-x86_64 sum=8de9809338f791dedfc73f5ee86f9a558bba59bfe8dc2f722917e63cc190a790 ;;
Darwin-arm64) jcode=macos-aarch64 sum=1e22ff92826da8984265ff16d21d7a068be12f999f6e30d1ff968f2c2ec5d6b8 ;;
*)
  echo "no pinned jcode for $(uname -s) $(uname -m)" >&2
  exit 1
  ;;
esac

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# fetch <url> <file> <sha256>
fetch() {
  [ -f "$2" ] && [ "$(sha256 "$2")" = "$3" ] && return 0
  mkdir -p "$(dirname "$2")"
  curl -sSfL --retry 3 -o "$2.part" "$1"
  if [ "$(sha256 "$2.part")" != "$3" ]; then
    echo "SHA-256 mismatch for $1: got $(sha256 "$2.part"), want $3" >&2
    rm -f "$2.part"
    exit 1
  fi
  mv "$2.part" "$2"
}

archive="$dest/jcode-$jcode_version-$jcode.tar.gz"
fetch "https://github.com/1jehuang/jcode/releases/download/$jcode_version/jcode-$jcode.tar.gz" "$archive" "$sum"
rm -rf "$dest/jcode" && mkdir -p "$dest/jcode"
tar -xzf "$archive" -C "$dest/jcode"
mv "$dest/jcode/jcode-$jcode" "$dest/jcode/jcode"

# Fonts for the screenshots. Sources and licenses: tests/e2e/FONTS.md.
fonts="$dest/fonts"
noto_cjk=https://raw.githubusercontent.com/notofonts/noto-cjk/Sans2.004/Sans/Mono
fetch "$noto_cjk/NotoSansMonoCJKjp-Regular.otf" "$fonts/mono-regular.otf" \
  4d01725be822d144cf9a56ade981e6fb920cd7a610b8fc24cc601a920beea5b9
fetch "$noto_cjk/NotoSansMonoCJKjp-Bold.otf" "$fonts/mono-bold.otf" \
  dfdffe149bc6cbf52860dabd8b8dadbca40ae87a4fbe143b55c0258db2dadfb8
fetch https://raw.githubusercontent.com/googlefonts/noto-emoji/v2.047/fonts/NotoColorEmoji.ttf "$fonts/emoji.ttf" \
  39ee3c587e10e89669b9ff32703261d10d5f9c4dd5ad147b6b5a1c5200591817
dejavu="$dest/dejavu-2.37.tar.bz2"
fetch https://github.com/dejavu-fonts/dejavu-fonts/releases/download/version_2_37/dejavu-fonts-ttf-2.37.tar.bz2 "$dejavu" \
  fa9ca4d13871dd122f61258a80d01751d603b4d3ee14095d65453b4e846e17d7
tar -xjf "$dejavu" -C "$fonts" --strip-components=2 dejavu-fonts-ttf-2.37/ttf/DejaVuSansMono.ttf
mv "$fonts/DejaVuSansMono.ttf" "$fonts/symbols.ttf"
