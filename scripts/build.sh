#!/bin/bash
# Build Deno Desktop distribution artifacts for EHT.
#
# Usage: scripts/build.sh <macos|linux>
#
# ADR-0003: the GUI is a Deno Desktop application.
# ADR-0005: macOS artifacts are signed + notarized when credentials are set;
# Linux artifacts are distributed unsigned.
# ADR-0008: every Provider SDK is pinned in deno.lock and embedded by
# deno desktop; vendor/ is the reproducible install + license audit workspace.
#
# Environment (macOS only):
# EHT_CODESIGN_IDENTITY  Developer ID Application identity for codesign.
# EHT_NOTARY_PROFILE     notarytool keychain profile for notarization.
#
# Deliverables:
# macos  dist/eht-macos-<arch>.zip containing a .app bundle.
# linux  dist/eht-linux-<arch>.AppImage per architecture.
set -euo pipefail

cd "$(dirname "$0")/.."
mkdir -p dist

platform="${1:-}"
case "${platform}" in
  macos)
    ARCHES=(aarch64-apple-darwin x86_64-apple-darwin)
    ;;
  linux)
    ARCHES=(x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)
    ;;
  *)
    echo "usage: $0 <macos|linux>" >&2
    exit 2
    ;;
esac

if [ ! -d vendor/node_modules ]; then
  echo "vendor/node_modules not found; bundling Provider SDKs first (ADR-0008)…"
  deno run -A scripts/bundle_sdks.ts
fi

for arch in "${ARCHES[@]}"; do
  if [ "${platform}" = "macos" ]; then
    app="dist/eht-${arch}.app"
    artifact="dist/eht-macos-${arch}.zip"
    echo "==> Building ${app}"
    deno desktop -A --exclude-unused-npm --target "${arch}" \
      --include src/adapters \
      --include src/tools/mcp_stdio.ts \
      --include src/ui \
      --output "${app}" main.ts

    if [ -n "${EHT_CODESIGN_IDENTITY:-}" ]; then
      echo "==> Signing ${app} (${EHT_CODESIGN_IDENTITY})"
      codesign --deep --force --options runtime \
        --sign "${EHT_CODESIGN_IDENTITY}" "${app}"
    else
      echo "warning: EHT_CODESIGN_IDENTITY not set; keeping Deno Desktop signature" >&2
    fi

    if [ -n "${EHT_NOTARY_PROFILE:-}" ]; then
      echo "==> Notarizing ${app} (keychain profile: ${EHT_NOTARY_PROFILE})"
      notary_zip="$(mktemp -t eht-notary).zip"
      ditto -c -k --norsrc --keepParent "${app}" "${notary_zip}"
      xcrun notarytool submit "${notary_zip}" \
        --keychain-profile "${EHT_NOTARY_PROFILE}" --wait
      rm -f "${notary_zip}"
      xcrun stapler staple "${app}"
    else
      echo "warning: EHT_NOTARY_PROFILE not set; skipping notarization (ADR-0005)" >&2
    fi

    rm -f "${artifact}"
    ditto -c -k --norsrc --keepParent "${app}" "${artifact}"
    echo "==> Wrote ${artifact}"
  else
    artifact="dist/eht-linux-${arch}.AppImage"
    echo "==> Building ${artifact}"
    deno desktop -A --exclude-unused-npm --target "${arch}" \
      --include src/adapters \
      --include src/tools/mcp_stdio.ts \
      --include src/ui \
      --output "${artifact}" main.ts
    echo "==> Wrote ${artifact}"
  fi
done

if [ "${platform}" = "macos" ]; then
  echo "macOS build complete: dist/eht-macos-{aarch64,x86_64}-apple-darwin.zip"
else
  echo "Linux build complete: dist/eht-linux-{x86_64,aarch64}-unknown-linux-gnu.AppImage"
fi
