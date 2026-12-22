# Distribute closed-source, prebuilt binaries to the general public

EHT will be distributed to an unspecified audience as a prebuilt application while remaining closed source rather than OSS. Distribution will be standardized on artifacts produced by Tauri's bundler: tagged macOS releases will publish only the signed and notarized `.dmg`; the `.app` is built but not uploaded separately, while Linux will use unsigned AppImage and deb packages. EHT will not operate a hosted server; jcode will manage model credentials in the user's own jcode home in this local-first architecture (ADR-0014). Because jcode is not bundled and the configured executable is used, bundling a third-party runtime into the distribution does not create a licensing issue.

## Amended

ADR-0016 removes the GUI: releases ship the `eht` binary as tarballs (macOS binaries signed and notarized) instead of Tauri bundles.

## Amended 2026-12-21

EHT is distributed as open source under Apache-2.0. Tagged releases are built
by dist for macOS (arm64/x86_64) and Linux (x86_64/arm64), published to GitHub
Releases with shell and Homebrew installers, and the formula is pushed to
`smartcrabai/homebrew-tap`. The dist migration does not preserve the former
macOS signing and notarization steps.
