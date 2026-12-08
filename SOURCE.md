# Corresponding Source and Build Information

For each release, the complete project source is the repository tree at the matching `v<version>` tag. GitHub's automatically generated source archives and the explicit `chatgpt-account-keeper-<version>-source.zip` release asset contain that tree, including build scripts and workflow definitions.

Build requirements and commands are documented in `README.md`. Exact Rust dependency versions for both `crates/keeper-core` and `app/src-tauri` are recorded in the repository root `Cargo.lock`. Exact frontend build dependency versions are recorded in `app/package-lock.json`. The pinned `mihomo` binary version and SHA-256 hashes are recorded in `build/runtime-versions.json`. Release packages do not bundle Node.js, `.NET`, Playwright, or Chromium.

The desktop application is a single-process Rust + Tauri 2 binary (`crates/keeper-core` + `app/`). The Tauri client embeds its frontend assets in the executable and loads them over a custom protocol rather than an HTTP server, so it does not offer program functionality over a network within the meaning of AGPL section 13.

The release packages include an unmodified, platform-specific `mihomo` executable under GPL-3.0. Its corresponding source is published as `mihomo-v1.19.29-source.zip` beside the release and is also available from https://github.com/MetaCubeX/mihomo/tree/v1.19.29. The installed package includes the exact GPL license and runtime-version record under `licenses/`.

Other dependency source locations and licenses are indexed in `THIRD_PARTY_NOTICES.md`, `Cargo.lock`, and `app/package-lock.json`.

## Release signing status

Formal Tauri releases use four independent integrity layers: Tauri updater signatures on NSIS,
macOS app archives and AppImage; Authenticode with a trusted timestamp on Windows; Developer ID
signing, notarization and stapling on macOS; and detached Minisign signatures for the Linux
AppImage and checksum manifest. `SHA256SUMS.release.txt` covers every public release asset.

The local Windows inspection script intentionally omits Authenticode and marks its output
`UNSIGNED-win-x64.txt`; that output cannot pass the cross-platform Draft gate and must not be
published as a formal release.
